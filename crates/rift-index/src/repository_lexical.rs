//! Path-specific lexical projections, keyed by row id within the repository index.

mod kept;
mod live;
mod pattern;
mod pieces;
mod search;

pub(crate) use kept::{FormerProjection, KEPT_SOURCE_BYTES_MIN, LargeFile};
pub(crate) use live::{follow, repair};
pub use search::{HistoryDeclaration, HistoryMatch};

use std::collections::BTreeSet;

use crate::lexical::{LexicalDocumentRecord, RepositoryLexicalRecord};
use crate::repository_generation::{DerivedRecords, LexicalRows};
use kept::Kept;
use pieces::{FilePieces, PieceWriter};
use rusqlite::{CachedStatement, Connection, Transaction, params};

/// The statements that create the lexical projection tables, in order.
pub(crate) fn layout() -> [String; 18] {
    [
        "CREATE TABLE repo_lexical_ready(
            generation INTEGER PRIMARY KEY REFERENCES repo_generations ON DELETE CASCADE
        )"
        .to_owned(),
        "CREATE TABLE repo_lexical_projections(
            id INTEGER PRIMARY KEY AUTOINCREMENT, path TEXT NOT NULL,
            documents INTEGER NOT NULL, tokens INTEGER NOT NULL, file_rows INTEGER NOT NULL,
            kept INTEGER NOT NULL
        )"
        .to_owned(),
        "CREATE INDEX repo_lexical_projections_kept ON repo_lexical_projections(kept)
            WHERE kept>0"
            .to_owned(),
        // Documents a projection serves that an earlier one of its path, `origin`, wrote:
        // the rows `first` to `last`, moved by `shift` bytes in the file since.
        "CREATE TABLE repo_lexical_runs(
            projection INTEGER NOT NULL, first INTEGER NOT NULL, last INTEGER NOT NULL,
            origin INTEGER NOT NULL, shift INTEGER NOT NULL, PRIMARY KEY(projection,first)
        ) WITHOUT ROWID"
            .to_owned(),
        "CREATE INDEX repo_lexical_runs_origin ON repo_lexical_runs(origin,first,last)".to_owned(),
        "CREATE TABLE repo_lexical_documents(
            id INTEGER PRIMARY KEY, projection INTEGER NOT NULL, identity TEXT NOT NULL,
            kind TEXT NOT NULL, byte_offset INTEGER, byte_length INTEGER NOT NULL,
            tokens INTEGER NOT NULL, fields TEXT, UNIQUE(projection,identity)
        )"
        .to_owned(),
        format!(
            "CREATE VIRTUAL TABLE repo_lexical_fts USING fts5(
            name,qualified_name,identifier_terms,signature,documentation,file_content,
            content='', contentless_delete=1, tokenize='{}'
        )",
            rift_ranking::CORPUS_TOKENIZER
        ),
        format!(
            "CREATE VIRTUAL TABLE repo_lexical_trigram USING fts5(
            file_content,content='',contentless_delete=1,detail=none,tokenize='{}'
        )",
            rift_ranking::TRIGRAM_TOKENIZER
        ),
        "CREATE VIRTUAL TABLE repo_lexical_words USING fts5vocab(repo_lexical_fts,'instance')"
            .to_owned(),
        // The pieces that hold the text of a large file's document, each with the words of
        // the document before it. Projections name one piece together while its text stays.
        "CREATE TABLE repo_lexical_pieces(
            projection INTEGER NOT NULL, document INTEGER NOT NULL, byte_offset INTEGER NOT NULL,
            byte_length INTEGER NOT NULL, piece INTEGER NOT NULL, first_token INTEGER NOT NULL,
            tokens INTEGER NOT NULL, PRIMARY KEY(projection,document,byte_offset)
        ) WITHOUT ROWID"
            .to_owned(),
        "CREATE INDEX repo_lexical_pieces_piece ON repo_lexical_pieces(
            piece,projection,document,first_token
        )"
        .to_owned(),
        format!(
            "CREATE VIRTUAL TABLE repo_lexical_piece_fts USING fts5(
            file_content,content='',contentless_delete=1,tokenize='{}'
        )",
            rift_ranking::CORPUS_TOKENIZER
        ),
        format!(
            "CREATE VIRTUAL TABLE repo_lexical_piece_trigram USING fts5(
            file_content,content='',contentless_delete=1,detail=none,tokenize='{}'
        )",
            rift_ranking::TRIGRAM_TOKENIZER
        ),
        "CREATE VIRTUAL TABLE repo_lexical_piece_words USING fts5vocab(
            repo_lexical_piece_fts,'instance'
        )"
        .to_owned(),
        // History rows live apart from the rows of served trees. The tables above then
        // hold current rows only, and their counts and scores never see history.
        "CREATE TABLE repo_history_versions(
            id INTEGER PRIMARY KEY, generation INTEGER NOT NULL, path TEXT NOT NULL,
            UNIQUE(generation,path)
        )"
        .to_owned(),
        "CREATE TABLE repo_history_documents(
            id INTEGER PRIMARY KEY, version INTEGER NOT NULL, identity TEXT NOT NULL,
            kind TEXT NOT NULL, byte_offset INTEGER, byte_length INTEGER NOT NULL,
            language TEXT NOT NULL, exact_kind TEXT NOT NULL, name TEXT NOT NULL,
            qualified_name TEXT NOT NULL, start INTEGER NOT NULL, end INTEGER NOT NULL,
            line INTEGER NOT NULL
        )"
        .to_owned(),
        "CREATE INDEX repo_history_documents_version ON repo_history_documents(version)".to_owned(),
        format!(
            "CREATE VIRTUAL TABLE repo_history_fts USING fts5(
            name,qualified_name,identifier_terms,signature,documentation,file_content,
            content='', contentless_delete=1, tokenize='{}'
        )",
            rift_ranking::CORPUS_TOKENIZER
        ),
    ]
}

/// Marks a generation's projections ready once its publication transaction staged them.
pub(crate) fn mark_ready(tx: &Transaction<'_>, generation: i64) -> rusqlite::Result<()> {
    tx.execute(
        "INSERT INTO repo_lexical_ready(generation) VALUES(?1)",
        [generation],
    )?;
    Ok(())
}

fn stored_length(bytes: usize) -> rusqlite::Result<i64> {
    i64::try_from(bytes).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn stored_offset(offset: u64) -> rusqlite::Result<i64> {
    i64::try_from(offset).map_err(|_| rusqlite::Error::InvalidQuery)
}

fn invalid_path() -> rusqlite::Error {
    rusqlite::Error::InvalidParameterName("lexical projection path".into())
}

fn invalid_payload(error: serde_json::Error) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Blob, Box::new(error))
}

/// The lexical units a projection holds. An encoded one that does not parse counts none
/// here; the write that stores it refuses it.
pub(crate) fn unit_count(rows: LexicalRows<'_>) -> usize {
    match rows {
        LexicalRows::Encoded(payload) => {
            serde_json::from_slice::<Vec<serde::de::IgnoredAny>>(payload)
                .map_or(0, |units| units.len())
        }
        LexicalRows::Derived(DerivedRecords(records)) => records.len(),
    }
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
    pieces: PieceWriter<'db>,
    /// The row id the next document takes. The transaction holds the only writer, so the ids
    /// follow the highest stored one.
    next: i64,
}

impl<'db> ProjectionWriter<'db> {
    pub(crate) fn new(db: &'db Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            db,
            projection: db.prepare_cached(
                "INSERT INTO repo_lexical_projections(path,documents,tokens,file_rows,kept)
                 VALUES(?1,0,0,0,0)",
            )?,
            totals: db.prepare_cached(
                "UPDATE repo_lexical_projections SET documents=?2,tokens=?3,file_rows=?4,
                 kept=?5 WHERE id=?1",
            )?,
            document: db.prepare_cached(
                "INSERT INTO repo_lexical_documents(id,projection,identity,kind,byte_offset,byte_length,tokens,fields)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            )?,
            words: db.prepare_cached(
                "INSERT INTO repo_lexical_fts(rowid,name,qualified_name,identifier_terms,signature,documentation,file_content)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
            )?,
            trigrams: db.prepare_cached(
                "INSERT INTO repo_lexical_trigram(rowid,file_content) VALUES(?1,?2)",
            )?,
            size: db.prepare_cached("SELECT sz FROM repo_lexical_fts_docsize WHERE id=?1")?,
            pieces: PieceWriter::new(db)?,
            next: db.query_row(
                "SELECT coalesce(max(id),0)+1 FROM repo_lexical_documents",
                [],
                |row| row.get(0),
            )?,
        })
    }

    /// Stages the lexical records of `path` and answers the projection's row id and
    /// its document count. The projection of a large file keeps the documents and the pieces
    /// of text of the former one that hold the same, and writes the others.
    pub(crate) fn stage(
        &mut self,
        path: &str,
        rows: LexicalRows<'_>,
        large: Option<&LargeFile<'_>>,
    ) -> rusqlite::Result<(i64, i64)> {
        let decoded: Vec<LexicalDocumentRecord>;
        let records = match rows {
            LexicalRows::Encoded(payload) => {
                decoded = serde_json::from_slice(payload).map_err(invalid_payload)?;
                decoded.as_slice()
            }
            LexicalRows::Derived(DerivedRecords(records)) => records,
        };
        let kept = match large {
            Some(file) => Kept::of(self.db, records, file)?,
            None => Kept::default(),
        };
        let mut pieces = large
            .map(|file| FilePieces::of(self.db, file))
            .transpose()?;
        self.projection.execute([path])?;
        let projection = self.db.last_insert_rowid();
        let mut total = 0i64;
        let mut files = 0i64;
        for (index, rec) in records.iter().enumerate() {
            if rec.path != path {
                return Err(invalid_path());
            }
            files += i64::from(rec.file_content.is_some());
            if let Some(tokens) = kept.tokens(index) {
                total += tokens;
                continue;
            }
            let id = self.next;
            self.next += 1;
            let in_pieces = match (&mut pieces, &rec.file_content) {
                (Some(pieces), Some(content)) => {
                    let document = (projection, id);
                    self.pieces
                        .write(pieces, document, rec.byte_offset, content)?
                }
                _ => None,
            };
            let content = rec.file_content.as_ref().filter(|_| in_pieces.is_none());
            self.words.execute(params![
                id,
                rec.name,
                rec.qualified_name,
                rec.identifier_terms,
                rec.signature,
                rec.documentation,
                content
            ])?;
            if let Some(content) = content {
                self.trigrams.execute(params![id, content])?;
            }
            let columns = rift_ranking::SearchableField::ALL.len();
            let tokens = in_pieces.unwrap_or_default()
                + self
                    .size
                    .query_row([id], |r| column_tokens(r.get_ref(0)?.as_blob()?, columns))?;
            self.document.execute(params![
                id,
                projection,
                rec.identity,
                rec.kind,
                rec.byte_offset,
                rec.byte_length,
                tokens,
                large.and_then(|_| kept::compared_fields(rec))
            ])?;
            total += tokens;
        }
        let documents = i64::try_from(records.len()).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let kept = kept.write(self.db, projection)?;
        self.totals
            .execute(params![projection, documents, total, files, kept])?;
        Ok((projection, documents))
    }
}

/// Writes the symbol rows of one retained file version. The rows hold what a history hit
/// shows, so a search reads no file to answer one.
pub(crate) struct HistoryWriter<'db> {
    db: &'db Connection,
    version: CachedStatement<'db>,
    document: CachedStatement<'db>,
    words: CachedStatement<'db>,
}

impl<'db> HistoryWriter<'db> {
    pub(crate) fn new(db: &'db Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            db,
            version: db.prepare_cached(
                "INSERT OR IGNORE INTO repo_history_versions(generation,path) VALUES(?1,?2)",
            )?,
            document: db.prepare_cached(
                "INSERT INTO repo_history_documents(version,identity,kind,byte_offset,byte_length,
                 language,exact_kind,name,qualified_name,start,end,line)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            )?,
            words: db.prepare_cached(
                "INSERT INTO repo_history_fts(rowid,name,qualified_name,identifier_terms,signature,documentation)
                 VALUES(?1,?2,?3,?4,?5,?6)",
            )?,
        })
    }

    /// Stages the symbol rows among the encoded records of `path` as `generation` holds
    /// it. Answers false, and writes nothing, when the version already holds its rows.
    pub(crate) fn stage(
        &mut self,
        generation: i64,
        path: &str,
        payload: &[u8],
    ) -> rusqlite::Result<bool> {
        if self.version.execute(params![generation, path])? == 0 {
            return Ok(false);
        }
        let version = self.db.last_insert_rowid();
        let records: Vec<RepositoryLexicalRecord> =
            serde_json::from_slice(payload).map_err(invalid_payload)?;
        for row in &records {
            let rec = &row.record;
            if rec.path != path {
                return Err(invalid_path());
            }
            let Some(declaration) = &row.declaration else {
                continue;
            };
            self.document.execute(params![
                version,
                rec.identity,
                rec.kind,
                rec.byte_offset,
                rec.byte_length,
                declaration.language.identity_segment(),
                declaration.exact_kind.0.as_str(),
                rec.name.as_deref().unwrap_or_default(),
                rec.qualified_name.as_deref().unwrap_or_default(),
                stored_offset(declaration.start)?,
                stored_offset(declaration.end)?,
                stored_offset(declaration.line)?
            ])?;
            self.words.execute(params![
                self.db.last_insert_rowid(),
                rec.name,
                rec.qualified_name,
                rec.identifier_terms,
                rec.signature,
                rec.documentation
            ])?;
        }
        Ok(true)
    }
}

// FTS5's documented %_docsize record contains one SQLite varint per indexed column.
// Column token counts fit an unsigned 32-bit integer under SQLite's text length limit.
fn column_tokens(bytes: &[u8], columns: usize) -> rusqlite::Result<i64> {
    let mut input = bytes.iter();
    let mut total = 0;
    for _ in 0..columns {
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

/// Deletes projections no generation path references, with the documents, pieces of text and
/// postings no other projection keeps. History rows go with the retained commit that held them.
pub(crate) fn release_unreferenced(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "DELETE FROM repo_lexical_projections WHERE id NOT IN
            (SELECT lexical FROM repo_paths WHERE lexical IS NOT NULL);
        DELETE FROM repo_lexical_runs WHERE projection NOT IN
            (SELECT id FROM repo_lexical_projections);
        DELETE FROM repo_lexical_trigram WHERE rowid IN (
            SELECT id FROM repo_lexical_documents d WHERE NOT EXISTS
                (SELECT 1 FROM repo_lexical_projections p WHERE p.id=d.projection)
            AND NOT EXISTS (SELECT 1 FROM repo_lexical_runs r
                WHERE r.origin=d.projection AND r.first<=d.id AND r.last>=d.id));
        DELETE FROM repo_lexical_fts WHERE rowid IN (
            SELECT id FROM repo_lexical_documents d WHERE NOT EXISTS
                (SELECT 1 FROM repo_lexical_projections p WHERE p.id=d.projection)
            AND NOT EXISTS (SELECT 1 FROM repo_lexical_runs r
                WHERE r.origin=d.projection AND r.first<=d.id AND r.last>=d.id));
        DELETE FROM repo_lexical_documents AS d WHERE NOT EXISTS
                (SELECT 1 FROM repo_lexical_projections p WHERE p.id=d.projection)
            AND NOT EXISTS (SELECT 1 FROM repo_lexical_runs r
                WHERE r.origin=d.projection AND r.first<=d.id AND r.last>=d.id);
        DELETE FROM repo_lexical_pieces WHERE projection NOT IN
            (SELECT id FROM repo_lexical_projections);
        DELETE FROM repo_lexical_piece_trigram WHERE rowid IN (
            SELECT id FROM repo_lexical_piece_fts_docsize WHERE id NOT IN
                (SELECT piece FROM repo_lexical_pieces));
        DELETE FROM repo_lexical_piece_fts WHERE rowid IN (
            SELECT id FROM repo_lexical_piece_fts_docsize WHERE id NOT IN
                (SELECT piece FROM repo_lexical_pieces));",
    )?;
    release_history(tx)
}

pub(crate) fn release_history(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "DELETE FROM repo_history_versions WHERE generation NOT IN
            (SELECT generation FROM repo_commits)
            AND NOT EXISTS(SELECT 1 FROM repo_root_files b
                WHERE b.generation=repo_history_versions.generation AND b.path=repo_history_versions.path);
        DELETE FROM repo_history_fts WHERE rowid IN (
            SELECT id FROM repo_history_documents d WHERE NOT EXISTS
                (SELECT 1 FROM repo_history_versions v WHERE v.id=d.version));
        DELETE FROM repo_history_documents WHERE NOT EXISTS
            (SELECT 1 FROM repo_history_versions v
             WHERE v.id=repo_history_documents.version);",
    )
}

const PRUNE_PROJECTION: &str = "DELETE FROM repo_lexical_projections WHERE id=?1
     AND NOT EXISTS (SELECT 1 FROM repo_paths WHERE lexical=?1)";

/// Choose once. Each write checks the current paths, including any published
/// since the read. `AUTOINCREMENT` prevents reuse of a projection id.
pub(crate) fn prune(
    path: &std::path::Path,
    step: &'static str,
    action: &dyn Fn(&'static str, Option<(usize, usize)>),
) -> rusqlite::Result<()> {
    const BATCH: usize = 64;
    let candidates = crate::compaction::run(path, |db| {
        db.prepare(
            "SELECT id FROM repo_lexical_projections WHERE NOT EXISTS
            (SELECT 1 FROM repo_paths WHERE lexical=repo_lexical_projections.id) ORDER BY id",
        )?
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()
    })?;
    let mut removed = Vec::new();
    for (i, batch) in candidates.chunks(BATCH).enumerate() {
        removed.extend(crate::compaction::run(path, |db| {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            let deleted = detach(&tx, batch)?;
            tx.commit()?;
            Ok(deleted)
        })?);
        action(step, Some((i * BATCH + batch.len(), candidates.len())));
    }
    if removed.is_empty() {
        return Ok(());
    }

    // Keep documents and pieces with their postings until they can be released
    // together. Publishers allocate ids from the highest document and piece.
    action("clearing unused search data", None);
    if crate::compaction::run(path, clear_if_empty)? {
        return Ok(());
    }
    // A surviving or newly published projection may keep runs of old documents.
    for (i, batch) in removed.chunks(BATCH).enumerate() {
        crate::compaction::run(path, |db| {
            let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            release_detached(&tx, batch)?;
            tx.commit()
        })?;
        action(
            "clearing unused search data",
            Some((i * BATCH + batch.len(), removed.len())),
        );
    }
    Ok(())
}

fn detach(tx: &Transaction<'_>, batch: &[i64]) -> rusqlite::Result<Vec<i64>> {
    let mut delete = tx.prepare(PRUNE_PROJECTION)?;
    let mut removed = Vec::new();
    for &id in batch {
        if delete.execute([id])? != 0 {
            removed.push(id);
        }
    }
    Ok(removed)
}

/// `FTS5` records a tombstone per deleted document. If no projection survives,
/// clear the whole table instead. Check under the same lock as the clear.
fn clear_if_empty(db: &mut Connection) -> rusqlite::Result<bool> {
    let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    if tx
        .prepare("SELECT 1 FROM repo_lexical_projections LIMIT 1")?
        .exists([])?
    {
        return Ok(false);
    }
    tx.execute_batch(
        "INSERT INTO repo_lexical_trigram(repo_lexical_trigram) VALUES('delete-all');
         INSERT INTO repo_lexical_fts(repo_lexical_fts) VALUES('delete-all');
         INSERT INTO repo_lexical_piece_trigram(repo_lexical_piece_trigram) VALUES('delete-all');
         INSERT INTO repo_lexical_piece_fts(repo_lexical_piece_fts) VALUES('delete-all');
         DELETE FROM repo_lexical_runs;
         DELETE FROM repo_lexical_pieces;
         DELETE FROM repo_lexical_documents;",
    )?;
    tx.commit()?;
    Ok(true)
}

/// Deletes at most `projections_max` projections no generation path references, with the
/// documents, pieces of text and postings no other projection keeps, and answers how many it
/// deleted.
pub(crate) fn release_projections(
    tx: &Transaction<'_>,
    projections_max: usize,
) -> rusqlite::Result<usize> {
    let limit = i64::try_from(projections_max).unwrap_or(i64::MAX);
    let projections = tx
        .prepare(
            "SELECT id FROM repo_lexical_projections WHERE id NOT IN
                (SELECT lexical FROM repo_paths WHERE lexical IS NOT NULL) LIMIT ?1",
        )?
        .query_map([limit], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    release_selected(tx, &projections)
}

pub(crate) fn release_selected(
    tx: &Transaction<'_>,
    projections: &[i64],
) -> rusqlite::Result<usize> {
    if projections.is_empty() {
        return Ok(0);
    }
    {
        let mut delete = tx.prepare("DELETE FROM repo_lexical_projections WHERE id=?1")?;
        for id in projections {
            delete.execute([id])?;
        }
    }
    release_detached(tx, projections)?;
    Ok(projections.len())
}

fn release_detached(tx: &Transaction<'_>, projections: &[i64]) -> rusqlite::Result<()> {
    // The projections whose documents may have no reader left: the deleted ones, and those
    // deleted earlier whose documents they kept.
    let mut origins = projections.iter().copied().collect::<BTreeSet<_>>();
    {
        let mut kept_of =
            tx.prepare("SELECT DISTINCT origin FROM repo_lexical_runs WHERE projection=?1")?;
        for id in projections {
            for origin in kept_of.query_map([id], |row| row.get::<_, i64>(0))? {
                origins.insert(origin?);
            }
        }
    }
    let mut pieces = BTreeSet::new();
    {
        let mut named = tx.prepare("SELECT piece FROM repo_lexical_pieces WHERE projection=?1")?;
        for id in projections {
            for piece in named.query_map([id], |row| row.get::<_, i64>(0))? {
                pieces.insert(piece?);
            }
        }
    }
    for statement in [
        "DELETE FROM repo_lexical_runs WHERE projection=?1",
        "DELETE FROM repo_lexical_pieces WHERE projection=?1",
    ] {
        let mut delete = tx.prepare(statement)?;
        for id in projections {
            delete.execute([id])?;
        }
    }
    let unserved = "SELECT d.id FROM repo_lexical_documents d WHERE d.projection=?1
        AND NOT EXISTS (SELECT 1 FROM repo_lexical_projections WHERE id=?1)
        AND NOT EXISTS (SELECT 1 FROM repo_lexical_runs r
            WHERE r.origin=?1 AND r.first<=d.id AND r.last>=d.id)";
    for (table, id) in [
        ("repo_lexical_trigram", "rowid"),
        ("repo_lexical_fts", "rowid"),
        ("repo_lexical_documents", "id"),
    ] {
        let mut delete = tx.prepare(&format!("DELETE FROM {table} WHERE {id} IN ({unserved})"))?;
        for origin in &origins {
            delete.execute([origin])?;
        }
    }
    for table in ["repo_lexical_piece_trigram", "repo_lexical_piece_fts"] {
        let mut delete = tx.prepare(&format!(
            "DELETE FROM {table} WHERE rowid=?1
             AND NOT EXISTS (SELECT 1 FROM repo_lexical_pieces WHERE piece=?1)"
        ))?;
        for piece in &pieces {
            delete.execute([piece])?;
        }
    }
    Ok(())
}

/// Merges the segments of the full-text indexes.
pub(crate) fn optimize(
    path: &std::path::Path,
    progress: &dyn Fn(rift_protocol::lock::IndexCompactStep),
) -> rusqlite::Result<()> {
    use rift_protocol::lock::IndexCompactStep;
    let tables = [
        "repo_lexical_fts",
        "repo_lexical_trigram",
        "repo_lexical_piece_fts",
        "repo_lexical_piece_trigram",
        "repo_history_fts",
    ];
    progress(IndexCompactStep::Tables {
        done: 0,
        total: tables.len(),
    });
    for (done, table) in tables.into_iter().enumerate() {
        crate::compaction::run(path, |db| {
            db.execute_batch(&format!("INSERT INTO {table}({table}) VALUES('optimize');"))
        })?;
        progress(IndexCompactStep::Tables {
            done: done + 1,
            total: tables.len(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests;
