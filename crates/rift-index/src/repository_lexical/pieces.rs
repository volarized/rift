//! The text of a large file, stored in pieces below its documents.
//!
//! A document of a large file holds up to `[search.text] max_chunk` bytes of its text, so an
//! edit of one line would write the words of all of it again. The text is stored in pieces of
//! whole lines instead, and a projection names the pieces each of its documents consists of.
//! A query reads the words of a piece as words of its document, at their place in it: ranks,
//! phrases, counts and ranges are those of the document, wherever it is cut.
//!
//! The cuts follow from the text around them alone. An edit moves the cuts near it, every
//! other piece holds the same text as before, and an edited file is cut as a new one is.

use std::collections::BTreeMap;

use rusqlite::{CachedStatement, Connection, params};

use super::{column_tokens, kept::LargeFile};

/// Bytes on both sides of a cut that hold no other cut chosen by the text.
const CUT_REACH_BYTES: usize = 8 << 10;

/// Bytes after which a text that offers no cut is cut at the next line.
const PIECE_BYTES_MAX: usize = 64 << 10;

/// Bytes before a line that decide whether the text is cut there.
const CUT_KEY_BYTES: usize = 4 << 10;

/// The first byte of each piece of `text` after the first piece, in order. Each is the start
/// of a line.
///
/// A line is chosen when the bytes before it, read backwards, sort after those before every
/// other line within [`CUT_REACH_BYTES`]; of equal ones, the first can be chosen. A stretch of
/// more than [`PIECE_BYTES_MAX`] bytes without a chosen line, as one of equal lines, is cut
/// at that size from its start on. A longer line stays whole.
fn cuts(text: &str) -> Vec<usize> {
    let bytes = text.as_bytes();
    let lines = text
        .match_indices('\n')
        .map(|(end, _)| end + 1)
        .filter(|start| *start < bytes.len())
        .collect::<Vec<_>>();
    let before = |line: usize| &bytes[line.saturating_sub(CUT_KEY_BYTES)..line - 1];
    let sorts_before =
        |held: usize, line: usize| sorts_before_backwards(before(held), before(line));
    let mut chosen = Vec::new();
    // The lines no later one sorts after yet, each with whether no earlier line within reach
    // sorts after it or equal to it.
    let mut open = Vec::<(usize, bool)>::new();
    for &line in &lines {
        while let Some(&(held, first)) = open.last()
            && sorts_before(held, line)
        {
            open.pop();
            if first && line - held > CUT_REACH_BYTES {
                chosen.push(held);
            }
        }
        let first = open
            .last()
            .is_none_or(|&(held, _)| line - held > CUT_REACH_BYTES);
        open.push((line, first));
    }
    chosen.extend(
        open.iter()
            .filter(|(_, first)| *first)
            .map(|(line, _)| line),
    );
    chosen.sort_unstable();

    let mut cuts = Vec::with_capacity(chosen.len());
    let mut start = 0;
    for next in chosen.into_iter().chain([bytes.len()]) {
        while next - start > PIECE_BYTES_MAX {
            let after = lines.partition_point(|line| *line <= start + PIECE_BYTES_MAX);
            let within = after
                .checked_sub(1)
                .map(|last| lines[last])
                .filter(|line| *line > start);
            let Some(cut) = within.or_else(|| lines.get(after).copied().filter(|cut| *cut < next))
            else {
                break;
            };
            cuts.push(cut);
            start = cut;
        }
        if next < bytes.len() {
            cuts.push(next);
            start = next;
        }
    }
    cuts
}

/// Whether `held`, read backwards, sorts before `line` read backwards.
///
/// The bytes before two lines of a repeating text differ far from their ends, if at all, so
/// blocks that are equal are passed over whole.
fn sorts_before_backwards(mut held: &[u8], mut line: &[u8]) -> bool {
    const BLOCK_BYTES: usize = 64;
    while let Some((held_rest, held_block)) = held.split_last_chunk::<BLOCK_BYTES>()
        && let Some((line_rest, line_block)) = line.split_last_chunk::<BLOCK_BYTES>()
        && held_block == line_block
    {
        (held, line) = (held_rest, line_rest);
    }
    held.iter().rev().lt(line.iter().rev())
}

/// One stored piece, and how many words it holds.
#[derive(Debug, Clone, Copy)]
struct Piece {
    id: i64,
    tokens: i64,
}

/// The cuts of one large file, and the stored pieces of its former projection by their text.
pub(super) struct FilePieces<'file> {
    source: &'file str,
    cuts: Vec<usize>,
    stored: BTreeMap<&'file [u8], Vec<Piece>>,
}

impl<'file> FilePieces<'file> {
    #[rift_tracing::timed("index.repository_text_pieces", component = "index")]
    pub(super) fn of(db: &Connection, file: &'file LargeFile<'_>) -> rusqlite::Result<Self> {
        let mut stored = BTreeMap::<_, Vec<_>>::new();
        if let Some(former) = &file.former {
            let mut query = db.prepare_cached(
                "SELECT byte_offset,byte_length,piece,tokens FROM repo_lexical_pieces
                 WHERE projection=?1",
            )?;
            let mut rows = query.query([former.id])?;
            while let Some(row) = rows.next()? {
                if let Some(text) = slice(&former.source, row.get(0)?, row.get(1)?) {
                    stored.entry(text).or_default().push(Piece {
                        id: row.get(2)?,
                        tokens: row.get(3)?,
                    });
                }
            }
        }
        Ok(Self {
            source: file.source,
            cuts: cuts(file.source),
            stored,
        })
    }

    /// The pieces of the text from `start` to `end`, each with its first byte in the file.
    fn within(&self, start: usize, end: usize) -> Vec<(usize, &'file str)> {
        let first = self.cuts.partition_point(|cut| *cut <= start);
        let last = self.cuts.partition_point(|cut| *cut < end);
        let mut pieces = Vec::new();
        let mut from = start;
        for &to in self.cuts[first..last].iter().chain([&end]) {
            pieces.push((from, &self.source[from..to]));
            from = to;
        }
        pieces
    }
}

/// The bytes of `text` from `offset` on, `length` of them.
fn slice(text: &[u8], offset: i64, length: i64) -> Option<&[u8]> {
    let start = usize::try_from(offset).ok()?;
    let length = usize::try_from(length).ok()?;
    text.get(start..start.checked_add(length)?)
}

/// Writes the pieces of large files within a publication transaction.
pub(super) struct PieceWriter<'db> {
    words: CachedStatement<'db>,
    trigrams: CachedStatement<'db>,
    size: CachedStatement<'db>,
    place: CachedStatement<'db>,
    /// The row id the next piece takes. Every stored piece is named by a projection.
    next: i64,
}

impl<'db> PieceWriter<'db> {
    pub(super) fn new(db: &'db Connection) -> rusqlite::Result<Self> {
        Ok(Self {
            words: db.prepare_cached(
                "INSERT INTO repo_lexical_piece_fts(rowid,file_content) VALUES(?1,?2)",
            )?,
            trigrams: db.prepare_cached(
                "INSERT INTO repo_lexical_piece_trigram(rowid,file_content) VALUES(?1,?2)",
            )?,
            size: db.prepare_cached("SELECT sz FROM repo_lexical_piece_fts_docsize WHERE id=?1")?,
            place: db.prepare_cached(
                "INSERT INTO repo_lexical_pieces(projection,byte_offset,byte_length,piece,document,first_token,tokens)
                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
            )?,
            next: db.query_row(
                "SELECT coalesce(max(piece),0)+1 FROM repo_lexical_pieces",
                [],
                |row| row.get(0),
            )?,
        })
    }

    /// Stores `content`, the text of the `document` at `offset`, as pieces `projection` names,
    /// and answers how many words it holds. A piece the former projection stored with the
    /// same text is named again. `None` for a text that is no part of the file's, as a
    /// notebook cell's: its document holds it.
    pub(super) fn write(
        &mut self,
        file: &mut FilePieces<'_>,
        (projection, document): (i64, i64),
        offset: Option<i64>,
        content: &str,
    ) -> rusqlite::Result<Option<i64>> {
        let Some(start) = offset
            .and_then(|offset| usize::try_from(offset).ok())
            .filter(|_| !content.is_empty())
        else {
            return Ok(None);
        };
        let end = start.saturating_add(content.len());
        if file.source.get(start..end) != Some(content) {
            return Ok(None);
        }
        let mut words = 0;
        for (first, text) in file.within(start, end) {
            let stored = file.stored.get_mut(text.as_bytes()).and_then(Vec::pop);
            let piece = match stored {
                Some(piece) => piece,
                None => self.store(text)?,
            };
            self.place.execute(params![
                projection,
                super::stored_length(first)?,
                super::stored_length(text.len())?,
                piece.id,
                document,
                words,
                piece.tokens
            ])?;
            words += piece.tokens;
        }
        Ok(Some(words))
    }

    fn store(&mut self, text: &str) -> rusqlite::Result<Piece> {
        let id = self.next;
        self.next += 1;
        self.words.execute(params![id, text])?;
        self.trigrams.execute(params![id, text])?;
        let tokens = self
            .size
            .query_row([id], |row| column_tokens(row.get_ref(0)?.as_blob()?, 1))?;
        Ok(Piece { id, tokens })
    }
}

#[cfg(test)]
mod tests;
