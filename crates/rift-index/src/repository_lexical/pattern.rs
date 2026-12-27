use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use rift_core::ProjectPath;
use rift_error::RiftError;
use rift_ranking::Prefilter;
use rusqlite::{Connection, params};

use super::live::{Live, OFFSET, PATH, SERVED};
use crate::{
    PatternCandidates,
    repository_generation::{RepositoryRead, RepositoryView},
};

impl RepositoryView {
    /// Selects the visible file ranges matching one generation's trigram prefilter.
    ///
    /// # Errors
    /// Returns a storage error for an unknown generation, invalid path or corrupt range.
    pub fn pattern_candidates(
        &self,
        generation: i64,
        prefilter: &Prefilter,
        line_bound: bool,
    ) -> Result<PatternCandidates, RiftError> {
        self.pin_generation(generation)?
            .pattern_candidates(prefilter, line_bound)
    }
}

impl RepositoryRead {
    /// Selects file ranges matching this snapshot's trigram prefilter.
    ///
    /// # Errors
    /// Returns a storage error for an invalid path or unreadable index.
    pub fn pattern_candidates(
        &self,
        prefilter: &Prefilter,
        line_bound: bool,
    ) -> Result<PatternCandidates, RiftError> {
        self.read("read generation trigram candidates", |db| {
            select(db, self.generation(), prefilter, line_bound)
        })
    }
}

fn select(
    tx: &Connection,
    generation: i64,
    prefilter: &Prefilter,
    line_bound: bool,
) -> rusqlite::Result<PatternCandidates> {
    let live = Live::of(tx, generation)?;
    if let Some(expression) = prefilter.row_expression().filter(|_| line_bound) {
        let found = rows(tx, live, &expression)?;
        return Ok(PatternCandidates::indexed(
            found.into_iter().map(|(path, span)| (path, Some(span))),
        ));
    }
    let mut holding = BTreeMap::new();
    for literal in prefilter.literals() {
        let found = rows(tx, live, &Prefilter::literal_expression(literal))?;
        holding.insert(
            literal,
            found
                .into_iter()
                .map(|(path, _)| path)
                .collect::<BTreeSet<_>>(),
        );
    }
    let files: BTreeSet<_> = holding.values().flatten().collect();
    let selected = files.into_iter().filter(|path| {
        prefilter.accepts_literals(&|literal| {
            holding
                .get(literal)
                .is_some_and(|files| files.contains(*path))
        })
    });
    Ok(PatternCandidates::indexed(
        selected.map(|path| (path.clone(), None)),
    ))
}

type FileRows = Vec<(ProjectPath, Range<u64>)>;

/// The served ranges of file text whose trigrams match `expression`: the documents that hold
/// their text themselves, and the pieces of the others. Pieces hold whole lines of their
/// document, and a literal lies within a line, so one of them holds all of it.
fn rows(tx: &Connection, live: Live, expression: &str) -> rusqlite::Result<FileRows> {
    let with = live.with;
    let mut stmt = tx.prepare_cached(&format!(
        "{with}
        SELECT {PATH},{OFFSET},d.byte_length FROM repo_lexical_trigram
        CROSS JOIN repo_lexical_documents d
        {SERVED}
        AND repo_lexical_trigram MATCH ?2 AND d.id=repo_lexical_trigram.rowid
        AND d.byte_offset IS NOT NULL
        UNION ALL
        SELECT live.path,s.byte_offset,s.byte_length FROM repo_lexical_piece_trigram
        CROSS JOIN repo_lexical_pieces s CROSS JOIN live
        WHERE repo_lexical_piece_trigram MATCH ?2 AND s.piece=repo_lexical_piece_trigram.rowid
        AND live.lexical=s.projection"
    ))?;
    let mut found = Vec::new();
    let mut rows = stmt.query(params![live.key, expression])?;
    while let Some(row) = rows.next()? {
        let path = ProjectPath::new(row.get::<_, String>(0)?)
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        let range = crate::lexical::stored_file_range(row.get(1)?, row.get(2)?)
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        found.push((path, range));
    }
    Ok(found)
}
