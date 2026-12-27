//! The rows of a large file an edit left as they were.
//!
//! A projection of a large file can serve documents an earlier projection of the same path
//! wrote. It names them in runs of row ids, each with the bytes its documents moved in the
//! file, and writes the changed documents alone. Which documents are unchanged is read from
//! their stored values.

use std::cmp::Reverse;
use std::collections::HashMap;

use rusqlite::{Connection, params};

use crate::lexical::LexicalDocumentRecord;

/// Source bytes from which a file's projection keeps unchanged documents. Below it, writing
/// the file again costs less than the values the comparison needs would take in the store.
pub(crate) const KEPT_SOURCE_BYTES_MIN: usize = crate::held_trees::HELD_FILE_BYTES_MIN;

/// Runs one projection names at most. A query looks up the runs of a matched document, and
/// every edit in the middle of a file splits one.
const RUNS_MAX: usize = 64;

/// Runs a projection past [`RUNS_MAX`] goes on with: its longest ones. The documents of the
/// others are written again, so the next edits split long runs only.
const RUNS_KEPT: usize = RUNS_MAX / 2;

/// The text of a large file, and the projection the new one replaces at its path.
pub(crate) struct LargeFile<'a> {
    pub(crate) source: &'a str,
    pub(crate) former: Option<FormerProjection>,
}

/// A stored projection with the source text its documents were cut from.
pub(crate) struct FormerProjection {
    pub(crate) id: i64,
    pub(crate) source: Vec<u8>,
}

/// Documents of consecutive row ids that `origin` wrote, all moved by `shift` bytes since.
#[derive(Debug, Clone, Copy)]
struct Run {
    origin: i64,
    first: i64,
    last: i64,
    shift: i64,
}

impl Run {
    /// Takes the documents of `next` in, when they follow this run.
    fn extended(&mut self, next: &Self) -> bool {
        let follows = self.origin == next.origin
            && self.shift == next.shift
            && self.last.checked_add(1) == Some(next.first);
        if follows {
            self.last = next.last;
        }
        follows
    }
}

/// What a projection keeps of the one before it.
#[derive(Debug, Default)]
pub(super) struct Kept {
    runs: Vec<Run>,
    /// The token count of each record's stored document. `None` for a record whose document
    /// is written.
    tokens: Vec<Option<i64>>,
}

impl Kept {
    /// The documents of the former projection that hold what `records` hold.
    pub(super) fn of(
        db: &Connection,
        records: &[LexicalDocumentRecord],
        file: &LargeFile<'_>,
    ) -> rusqlite::Result<Self> {
        let Some(former) = &file.former else {
            return Ok(Self::default());
        };
        let mut stored = stored_documents(db, former.id)?;
        let documents = records
            .iter()
            .map(|record| {
                stored
                    .remove(&record.identity)?
                    .holds(record, file.source, &former.source)
            })
            .collect::<Vec<_>>();
        let runs = runs(documents.iter().flatten().map(|(row, _)| *row).collect());
        let kept = |id| {
            let after = runs.partition_point(|run| run.first <= id);
            after
                .checked_sub(1)
                .is_some_and(|index| runs[index].last >= id)
        };
        let tokens = documents
            .into_iter()
            .map(|document| {
                document
                    .filter(|(row, _)| kept(row.first))
                    .map(|(_, tokens)| tokens)
            })
            .collect();
        Ok(Self { runs, tokens })
    }

    /// The token count of the stored document the record at `index` keeps.
    pub(super) fn tokens(&self, index: usize) -> Option<i64> {
        self.tokens.get(index).copied().flatten()
    }

    /// Names the kept documents as `projection`'s, and answers how many they are.
    pub(super) fn write(&self, db: &Connection, projection: i64) -> rusqlite::Result<i64> {
        let mut insert = db.prepare_cached(
            "INSERT INTO repo_lexical_runs(projection,first,last,origin,shift)
             VALUES(?1,?2,?3,?4,?5)",
        )?;
        let mut documents = 0;
        for run in &self.runs {
            insert.execute(params![
                projection, run.first, run.last, run.origin, run.shift
            ])?;
            documents += run.last - run.first + 1;
        }
        Ok(documents)
    }
}

/// The runs of `rows`, by row id: all of them, or the longest ones when they are too many.
fn runs(mut rows: Vec<Run>) -> Vec<Run> {
    rows.sort_unstable_by_key(|row| row.first);
    let mut runs = Vec::<Run>::new();
    for row in rows {
        if !runs.last_mut().is_some_and(|run| run.extended(&row)) {
            runs.push(row);
        }
    }
    if runs.len() > RUNS_MAX {
        runs.sort_by_key(|run| Reverse(run.last - run.first));
        runs.truncate(RUNS_KEPT);
        runs.sort_unstable_by_key(|run| run.first);
    }
    runs
}

/// One document a stored projection serves.
struct StoredDocument {
    id: i64,
    origin: i64,
    kind: String,
    /// Its first byte in the text of the projection that wrote it.
    written_at: Option<i64>,
    /// The bytes it moved from there to the text of the projection that serves it.
    shift: i64,
    byte_length: i64,
    tokens: i64,
    fields: Option<String>,
}

impl StoredDocument {
    /// This document as a run of one row, and its token count, when it holds what `record` of
    /// the text `source` holds. `former` is the text of the projection that serves it.
    fn holds(
        self,
        record: &LexicalDocumentRecord,
        source: &str,
        former: &[u8],
    ) -> Option<(Run, i64)> {
        if self.kind != record.kind
            || self.byte_length != record.byte_length
            || self.fields? != compared_fields(record, source)?
        {
            return None;
        }
        if let Some(content) = &record.file_content
            && !holds_at(former, self.written_at?.checked_add(self.shift)?, content)
        {
            return None;
        }
        let shift = match (self.written_at, record.byte_offset) {
            (Some(written), Some(now)) => now.checked_sub(written)?,
            (None, None) => 0,
            _ => return None,
        };
        let run = Run {
            origin: self.origin,
            first: self.id,
            last: self.id,
            shift,
        };
        Some((run, self.tokens))
    }
}

/// Whether `text` holds `content` from the byte `offset` on.
fn holds_at(text: &[u8], offset: i64, content: &str) -> bool {
    usize::try_from(offset)
        .ok()
        .and_then(|first| text.get(first..first.checked_add(content.len())?))
        == Some(content.as_bytes())
}

/// The searched fields of `record` as its document stores them for the comparison. The text
/// of the file is not among them: the store holds it as the file's source, and the value
/// says that the document has one. `None` for a document whose text is no part of `source`,
/// as a notebook cell's, which is written with every edit.
pub(super) fn compared_fields(record: &LexicalDocumentRecord, source: &str) -> Option<String> {
    if let Some(content) = &record.file_content
        && !holds_at(source.as_bytes(), record.byte_offset?, content)
    {
        return None;
    }
    serde_json::to_string(&(
        &record.name,
        &record.qualified_name,
        &record.identifier_terms,
        &record.signature,
        &record.documentation,
        record.file_content.is_some(),
    ))
    .ok()
}

/// The documents `projection` serves, its own and the kept ones, by identity.
fn stored_documents(
    db: &Connection,
    projection: i64,
) -> rusqlite::Result<HashMap<String, StoredDocument>> {
    db.prepare_cached(
        "SELECT d.identity,d.id,d.projection,d.kind,d.byte_offset,0,d.byte_length,d.tokens,
            d.fields
         FROM repo_lexical_documents d WHERE d.projection=?1
         UNION ALL
         SELECT d.identity,d.id,d.projection,d.kind,d.byte_offset,r.shift,d.byte_length,
            d.tokens,d.fields
         FROM repo_lexical_runs r CROSS JOIN repo_lexical_documents d
         WHERE r.projection=?1 AND d.id BETWEEN r.first AND r.last",
    )?
    .query_map([projection], |row| {
        Ok((
            row.get(0)?,
            StoredDocument {
                id: row.get(1)?,
                origin: row.get(2)?,
                kind: row.get(3)?,
                written_at: row.get(4)?,
                shift: row.get(5)?,
                byte_length: row.get(6)?,
                tokens: row.get(7)?,
                fields: row.get(8)?,
            },
        ))
    })?
    .collect()
}
