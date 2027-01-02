use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt::Write as _;
use std::sync::OnceLock;

use rift_core::ProjectPath;
use rift_error::RiftError;
use rift_ranking::{
    BodyTerms, ColumnWeights, CorpusFrequencies, FieldSet, FileRowFrequencies, InverseFrequencies,
    ParsedQuery, QUERY_PREFIX_ALPHANUMERIC_MIN, QueryPhase, RowFrequencies, ScoreRefusal,
    SearchableField, bm25,
};
use rusqlite::{Connection, params, params_from_iter, types::Value};

use super::live::{Live, OFFSET, PATH, SERVED, Totals};
use crate::lexical::{
    LexicalDocumentRecord, LexicalMatch, LexicalRanking, repository_lexical_match,
};
use crate::repository_generation::{RepositoryRead, RepositoryView};

impl RepositoryView {
    /// Ranks the rows visible in a historical generation under this policy.
    ///
    /// # Errors
    /// Returns an error for an unknown generation or an unreadable index.
    pub fn search_lexical(
        &self,
        generation: i64,
        query: &ParsedQuery,
        phase: QueryPhase,
        path: Option<&ProjectPath>,
    ) -> Result<LexicalRanking, RiftError> {
        self.pin_generation(generation)?
            .search_lexical(query, phase, path)
    }

    /// Counts visible file rows and their exact vocabulary entries in a historical generation.
    ///
    /// # Errors
    /// Returns an error for an unknown generation or an unreadable index.
    pub fn lexical_frequencies(
        &self,
        generation: i64,
        terms: &BodyTerms,
    ) -> Result<FileRowFrequencies, RiftError> {
        self.pin_generation(generation)?.lexical_frequencies(terms)
    }
}

impl RepositoryRead {
    /// Ranks the rows visible in this snapshot using its document frequencies and lengths.
    ///
    /// # Errors
    /// Returns an error for an unreadable index or invalid full-text expression.
    pub fn search_lexical(
        &self,
        query: &ParsedQuery,
        phase: QueryPhase,
        path: Option<&ProjectPath>,
    ) -> Result<LexicalRanking, RiftError> {
        let rows = self.read("search generation lexical rows", |db| {
            if query.is_empty() {
                return Ok(Vec::new());
            }
            // An embedded NUL in a quoted member terminates SQLite's MATCH expression.
            if query
                .members()
                .iter()
                .any(|member| member.text().contains('\0'))
            {
                db.prepare_cached(
                    "SELECT rowid FROM repo_lexical_fts WHERE repo_lexical_fts MATCH ?1 LIMIT 1",
                )?
                .exists([query.render(phase)])?;
            }
            ranked(db, self.generation(), query, phase, path)
        })?;
        let matches = rows
            .into_iter()
            .map(|hit| repository_lexical_match(&hit.record, hit.rank, hit.fields))
            .collect::<Result<_, _>>()?;
        Ok(LexicalRanking::from_matches(matches))
    }

    /// Counts file rows and exact vocabulary entries in this snapshot.
    ///
    /// # Errors
    /// Returns a storage error if the vocabulary cannot be read.
    pub fn lexical_frequencies(&self, terms: &BodyTerms) -> Result<FileRowFrequencies, RiftError> {
        self.read("read generation term frequencies", |db| {
            let live = Live::of(db, self.generation())?;
            let rows =
                u64::try_from(live.totals.file_rows).map_err(|_| rusqlite::Error::InvalidQuery)?;
            // The join order looks up each matched row; no part of it reads every
            // projection.
            let mut statement = db.prepare_cached(&format!(
                "{}, matching AS MATERIALIZED (
                    SELECT DISTINCT doc FROM repo_lexical_words
                    WHERE term=?2 AND col='file_content'
                    UNION
                    SELECT s.document FROM repo_lexical_piece_words w
                    CROSS JOIN repo_lexical_pieces s
                    WHERE w.term=?2 AND s.piece=w.doc
                ) SELECT count(*) FROM matching
                CROSS JOIN repo_lexical_documents d
                {SERVED} AND d.id=matching.doc",
                live.with
            ))?;
            let mut counts = Vec::new();
            for term in terms.iter() {
                let count =
                    statement.query_row(params![live.key, term], |row| count_row(row, 0))?;
                counts.push((term.to_owned(), count));
            }
            Ok(FileRowFrequencies::new(rows, counts))
        })
    }
}

/// The declaration a history row names, as the fill stored it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryDeclaration {
    language: rift_core::Language,
    exact_kind: rift_core::ExactKind,
    name: String,
    qualified_name: String,
    range: std::ops::Range<u64>,
    line: u64,
}

impl HistoryDeclaration {
    /// The language the declaration is written in.
    #[must_use]
    pub const fn language(&self) -> &rift_core::Language {
        &self.language
    }

    /// The kind the language names the declaration with.
    #[must_use]
    pub const fn exact_kind(&self) -> &rift_core::ExactKind {
        &self.exact_kind
    }

    /// The declaration's own name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The declaration's qualified name.
    #[must_use]
    pub fn qualified_name(&self) -> &str {
        &self.qualified_name
    }

    /// The declaration's byte range in its file.
    #[must_use]
    pub const fn range(&self) -> &std::ops::Range<u64> {
        &self.range
    }

    /// The 1-based line the declaration begins on in its file.
    #[must_use]
    pub const fn line(&self) -> u64 {
        self.line
    }
}

/// One symbol row that a retained commit generation holds and the served generation does not.
#[derive(Debug, Clone, PartialEq)]
pub struct HistoryMatch {
    lexical: LexicalMatch,
    commit: String,
    generation: i64,
    declaration: HistoryDeclaration,
}

impl HistoryMatch {
    /// The retained commit generation that published the file version the row belongs to.
    #[must_use]
    pub const fn generation(&self) -> i64 {
        self.generation
    }

    /// The declaration the row names.
    #[must_use]
    pub const fn declaration(&self) -> &HistoryDeclaration {
        &self.declaration
    }

    /// The newest row of the identity that matches the query, as its commit generation
    /// stores it.
    #[must_use]
    pub const fn lexical(&self) -> &LexicalMatch {
        &self.lexical
    }

    /// The Git commit id of the newest retained commit whose tree still held the
    /// declaration, whether or not its version there matches the query.
    #[must_use]
    pub fn commit(&self) -> &str {
        &self.commit
    }
}

// The scope of the served generation.
const SCOPE: &str = "(SELECT scope FROM repo_generations WHERE id=?1)";

static HISTORY_QUERY: OnceLock<String> = OnceLock::new();

/// The history query. Matching rows are scored by the history index alone, and the newest
/// row of each identity stands for it. Materialize the full-text scores while the
/// matching cursor is active. With one `max()`, `SQLite` takes the other columns from
/// the row with that maximum position. Check the served file once per identity.
///
/// For each kept row the query then walks the retained commits that wrote its path, from
/// the row's own commit on. The newest of them whose version holds the identity is the
/// last version of the declaration, whether or not that version matches the query. The
/// first later commit that wrote the path replaced or removed it. A missing projection
/// makes that answer uncertain, unless the file was deleted or the served tree already
/// supplies that exact version. In those two cases the identity is known to be absent.
/// Only a missing version needs a second lookup to compare source keys and template interpretations.
fn history_query() -> String {
    let weights = crate::lexical::rank_weights();
    let mut sql = format!(
        "WITH RECURSIVE ancestors(id,depth) AS (
            VALUES(?1,0) UNION ALL SELECT g.parent,a.depth+1 FROM ancestors a
            JOIN repo_generations g ON g.id=a.id WHERE g.parent IS NOT NULL
        ), matched AS MATERIALIZED (
            SELECT d.id,v.path,d.identity,d.kind,d.byte_offset,d.byte_length,
            bm25(repo_history_fts,{weights}) AS rank"
    );
    for (index, field) in SearchableField::ALL.into_iter().enumerate() {
        let isolated = crate::lexical::isolated_weights(field);
        let _ = write!(sql, ",bm25(repo_history_fts,{isolated}) AS field{index}");
    }
    let _ = write!(
        sql,
        ",c.position,c.generation,d.language,d.exact_kind,d.name,d.qualified_name,
            d.start,d.end,d.line
            FROM repo_history_fts
            CROSS JOIN repo_history_documents d
            CROSS JOIN repo_history_versions v
            CROSS JOIN repo_commits c
            WHERE repo_history_fts MATCH ?2 AND d.id=repo_history_fts.rowid
            AND v.id=d.version AND (?3 IS NULL OR v.path=?3)
            AND c.generation=coalesce((
                SELECT r.generation FROM repo_root_files b JOIN repo_roots r ON r.id=b.root
                WHERE b.generation=v.generation AND b.path=v.path
                AND r.scope={SCOPE} AND r.selection=?4
            ),v.generation) AND c.scope={SCOPE} AND c.selection=?4
        ), newest AS MATERIALIZED (
            SELECT *, max(position) FROM matched GROUP BY identity
        ), served AS MATERIALIZED (
            SELECT path,lexical,source,angular FROM (
                SELECT p.path,p.lexical,p.source,p.angular,
                    row_number() OVER (PARTITION BY p.path ORDER BY a.depth) AS nearest
                FROM (SELECT DISTINCT path FROM newest) n
                JOIN repo_paths p ON p.path=n.path
                JOIN ancestors a ON a.id=p.generation
            ) WHERE nearest=1 AND lexical IS NOT NULL
        ), kept AS MATERIALIZED (
            SELECT n.* FROM newest n WHERE NOT EXISTS(
                SELECT 1 FROM served s
                JOIN repo_lexical_documents c ON c.projection=s.lexical AND c.identity=n.identity
                WHERE s.path=n.path)
            AND NOT EXISTS(
                SELECT 1 FROM served s
                JOIN repo_lexical_runs r ON r.projection=s.lexical
                JOIN repo_lexical_documents c ON c.projection=r.origin AND c.identity=n.identity
                    AND c.id BETWEEN r.first AND r.last
                WHERE s.path=n.path)
            ORDER BY n.rank,n.identity
        ), written AS MATERIALIZED (
            SELECT k.identity,w.position,CASE
                WHEN v.id IS NOT NULL THEN EXISTS(
                    SELECT 1 FROM repo_history_documents d
                    WHERE d.version=v.id AND d.identity=k.identity)
                WHEN EXISTS(
                    SELECT 1 FROM repo_paths f LEFT JOIN served s ON s.path=f.path
                    WHERE f.generation=p.generation AND f.path=p.path
                    AND (f.source IS NULL OR (f.source=s.source AND f.angular=s.angular))) THEN 0
            END AS holds
            FROM kept k
            JOIN repo_paths p ON p.path=k.path
            JOIN repo_commits w ON w.generation=p.generation
            LEFT JOIN repo_history_versions v ON v.generation=p.generation AND v.path=p.path
            WHERE w.scope={SCOPE} AND w.selection=?4 AND w.position>k.position
        ), latest AS (
            SELECT identity,max(position) FILTER (WHERE holds) AS held,
                   count(holds)<count(*) AS missing
            FROM written GROUP BY identity
        )
        SELECT k.*,(
            SELECT min(r.position) FROM written r WHERE r.identity=k.identity
            AND r.position>coalesce(h.held,k.position)
        ) AS replaced, coalesce(h.missing,0) AS missing
        FROM kept k LEFT JOIN latest h ON h.identity=k.identity ORDER BY k.rank,k.identity"
    );
    sql
}

impl RepositoryRead {
    /// Ranks symbol rows that retained commit generations hold and this snapshot does not
    /// serve, best first.
    ///
    /// Matching rows group by identity, and the row of the newest generation that
    /// published one stands for the group. An identity this snapshot serves is left out.
    /// Each answer names the newest retained commit whose tree still held the
    /// declaration, whether or not that version matches the query.
    ///
    /// # Errors
    /// Returns an error for an unreadable index or invalid full-text expression.
    pub fn search_history(
        &self,
        query: &ParsedQuery,
        phase: QueryPhase,
        path: Option<&ProjectPath>,
    ) -> Result<Vec<HistoryMatch>, RiftError> {
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let sql = HISTORY_QUERY.get_or_init(history_query);
        let rows = self.read("search retained history rows", |db| {
            let mut stmt = db.prepare_cached(sql)?;
            let missing = stmt.column_count() - 1;
            let replaced = missing - 1;
            let mut withheld = 0usize;
            let kept = stmt
                .query_map(
                    params![
                        self.generation(),
                        query.render(phase),
                        path.map(ProjectPath::as_str),
                        self.selection()
                    ],
                    |row| {
                        if row.get::<_, bool>(missing)? {
                            withheld += 1;
                            return Ok(None);
                        }
                        let mut fields = FieldSet::EMPTY;
                        for (index, field) in SearchableField::ALL.into_iter().enumerate() {
                            if row.get::<_, f64>(7 + index)? != 0.0 {
                                fields = fields.with(field);
                            }
                        }
                        let column = 7 + SearchableField::ALL.len();
                        Ok(Some((
                            Hit {
                                record: metadata(row)?,
                                rank: row.get(6)?,
                                fields,
                                members: 0,
                            },
                            row.get::<_, Option<i64>>(replaced)?,
                            row.get::<_, i64>(column + 1)?,
                            stored_declaration(row, column + 2)?,
                        )))
                    },
                )?
                .filter_map(Result::transpose)
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if withheld > 0 {
                rift_tracing::warn!(
                    component = "index",
                    operation = "index.history_search",
                    withheld,
                    "withheld history matches until missing file versions are indexed"
                );
            }
            if kept.is_empty() {
                return Ok(Vec::new());
            }
            // Retained commits by position, read once for the rows that are returned.
            let retained = db
                .prepare_cached(&format!(
                    "SELECT position,oid FROM repo_commits
                     WHERE scope={SCOPE} AND selection=?2 ORDER BY position"
                ))?
                .query_map(params![self.generation(), self.selection()], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<rusqlite::Result<Vec<(i64, String)>>>()?;
            kept.into_iter()
                .map(|(hit, replaced, generation, declaration)| {
                    let before = retained
                        .partition_point(|(held, _)| replaced.is_none_or(|next| *held < next));
                    let commit = before
                        .checked_sub(1)
                        .and_then(|last| retained.get(last))
                        .map(|(_, commit)| commit.clone())
                        .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                    Ok((hit, commit, generation, declaration))
                })
                .collect::<rusqlite::Result<Vec<_>>>()
        })?;
        rows.into_iter()
            .map(|(hit, commit, generation, declaration)| {
                Ok(HistoryMatch {
                    lexical: repository_lexical_match(&hit.record, hit.rank, hit.fields)?,
                    commit,
                    generation,
                    declaration,
                })
            })
            .collect()
    }

    /// Reads the text of the declaration `matched` names out of the file version that
    /// holds it. Only the declaration's bytes leave the store. `None` when the version is
    /// gone or the bytes are not text.
    ///
    /// # Errors
    /// Returns an error for an unreadable index.
    pub fn history_text(&self, matched: &HistoryMatch) -> Result<Option<String>, RiftError> {
        use rusqlite::OptionalExtension as _;
        let range = matched.declaration().range();
        let path = std::path::Path::new(matched.lexical().path().as_str());
        if rift_core::source_text::python_path(path) {
            let text=self.read("read Python history source",|db|{
                db.prepare_cached("SELECT CAST(s.bytes AS BLOB) FROM repo_paths p JOIN repo_payloads s ON s.source_key=p.source WHERE p.generation=?1 AND p.path=?2")?
                    .query_row(params![matched.generation(),matched.lexical().path().as_str()],|row|row.get::<_,Vec<u8>>(0)).optional()
            })?;
            let Some(text) = text.and_then(|bytes| String::from_utf8(bytes).ok()) else {
                return Ok(None);
            };
            let mut selected = rift_protocol::read::TextRange {
                start: range.start,
                end: range.end,
            };
            if let Some(map) = rift_core::source_text::byte_map(path, &text)? {
                let Some(decoded) = map.decoded_range(&selected) else {
                    return Ok(None);
                };
                selected = decoded;
            }
            let (Ok(start), Ok(end)) = (
                usize::try_from(selected.start),
                usize::try_from(selected.end),
            ) else {
                return Ok(None);
            };
            return Ok(text.get(start..end).map(str::to_owned));
        }
        let offset = |value: u64| i64::try_from(value).map_err(|_| rusqlite::Error::InvalidQuery);
        let bytes = self.read("read history declaration text", |db| {
            db.prepare_cached(
                "SELECT substr(CAST(s.bytes AS BLOB),?3+1,?4-?3) FROM repo_paths p
                 JOIN repo_payloads s ON s.source_key=p.source
                 WHERE p.generation=?1 AND p.path=?2",
            )?
            .query_row(
                params![
                    matched.generation(),
                    matched.lexical().path().as_str(),
                    offset(range.start)?,
                    offset(range.end)?
                ],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()
        })?;
        Ok(bytes.and_then(|bytes| String::from_utf8(bytes).ok()))
    }
}

/// The declaration facts a history row stores from column `first` on.
fn stored_declaration(
    row: &rusqlite::Row<'_>,
    first: usize,
) -> rusqlite::Result<HistoryDeclaration> {
    let language: String = row.get(first)?;
    let language = rift_core::Language::from_identity_segment(&language).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            first,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })?;
    let offset = |column: usize| {
        u64::try_from(row.get::<_, i64>(column)?).map_err(|_| rusqlite::Error::InvalidQuery)
    };
    Ok(HistoryDeclaration {
        language,
        exact_kind: rift_core::ExactKind(row.get(first + 1)?),
        name: row.get(first + 2)?,
        qualified_name: row.get(first + 3)?,
        range: offset(first + 4)?..offset(first + 5)?,
        line: offset(first + 6)?,
    })
}

fn count_row(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    u64::try_from(row.get::<_, i64>(index)?).map_err(|_| rusqlite::Error::InvalidQuery)
}

struct Hit {
    record: LexicalDocumentRecord,
    rank: f64,
    fields: FieldSet,
    members: u32,
}

/// One row's hit and the frequencies `bm25` reads for it, gathered phrase by phrase.
struct Gathered {
    hit: Hit,
    length: u64,
    instances: Vec<[u64; SearchableField::ALL.len()]>,
}

fn ranked(
    tx: &Connection,
    generation: i64,
    query: &ParsedQuery,
    phase: QueryPhase,
    path: Option<&ProjectPath>,
) -> rusqlite::Result<Vec<Hit>> {
    let live = Live::of(tx, generation)?;
    let Totals {
        documents, tokens, ..
    } = live.totals;
    if tokens == 0 {
        return Ok(Vec::new());
    }
    let stored: i64 = tx
        .prepare_cached("SELECT coalesce(sum(documents),0) FROM repo_lexical_projections")?
        .query_row([], |row| row.get(0))?;
    let has_pieces = tx
        .prepare_cached("SELECT 1 FROM repo_lexical_pieces LIMIT 1")?
        .exists([])?;
    if documents == stored && !has_pieces {
        // A stored projection serves every stored document, and only one projection is live
        // per path. Equal document counts prove that the entire corpus is live. The words of
        // a document in pieces are in an index of their own, which this ranking never reads.
        return native_ranking(tx, live, query, phase, path);
    }
    let documents = u64::try_from(documents).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let tokens = u64::try_from(tokens).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let tokenizer = QueryTokenizer::new()?;
    let mut members: Vec<_> = query.members().iter().enumerate().collect();
    if phase == QueryPhase::Broad {
        // The native broad expression puts required phrases before its term alternation.
        members.sort_by_key(|(_, member)| !member.is_phrase());
    }
    // Phrases are numbered in the order the native expression carries them.
    let phrases = members.len();
    let mut required = 0u32;
    let mut optional = 0u32;
    let mut rows_holding = vec![0_u64; phrases];
    let mut gathered = HashMap::<i64, Gathered>::new();
    for (phrase, (index, member)) in members.into_iter().enumerate() {
        let mask = 1u32 << index;
        if phase == QueryPhase::Precise || member.is_phrase() {
            required |= mask;
        } else {
            optional |= mask;
        }
        let terms = tokenizer.tokens(member.text())?;
        if terms.is_empty() {
            continue;
        }
        let prefix =
            !member.is_phrase() && member.text().chars().count() >= QUERY_PREFIX_ALPHANUMERIC_MIN;
        let (sql, values) = occurrences(live, terms, prefix);
        let mut stmt = tx.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(values))?;
        while let Some(row) = rows.next()? {
            rows_holding[phrase] += 1;
            if let Some(path) = path
                && row.get_ref(1)?.as_str()? != path.as_str()
            {
                continue;
            }
            let id: i64 = row.get(0)?;
            let held = match gathered.entry(id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(Gathered {
                    hit: Hit {
                        record: metadata(row)?,
                        rank: 0.0,
                        fields: FieldSet::EMPTY,
                        members: 0,
                    },
                    length: count_row(row, 6)?,
                    instances: vec![[0; SearchableField::ALL.len()]; phrases],
                }),
            };
            held.hit.members |= mask;
            for (position, field) in SearchableField::ALL.iter().enumerate() {
                let count = count_row(row, 7 + position)?;
                if count != 0 {
                    held.hit.fields = held.hit.fields.with(*field);
                }
                held.instances[phrase][position] = count;
            }
        }
    }
    let corpus = CorpusFrequencies::new(documents, tokens, rows_holding);
    let mut results = admitted(gathered, &corpus, required, optional)?;
    let order = |a: &Hit, b: &Hit| {
        a.rank
            .total_cmp(&b.rank)
            .then_with(|| a.record.identity.cmp(&b.record.identity))
    };
    results.sort_unstable_by(order);
    Ok(results)
}

/// The gathered rows that hold every required member and, when the query has optional
/// members, at least one of them, each ranked by FTS5's `bm25` over `corpus` under the
/// arithmetic the linked FTS5 uses. The inverse frequencies are computed once, not per row.
fn admitted(
    gathered: HashMap<i64, Gathered>,
    corpus: &CorpusFrequencies,
    required: u32,
    optional: u32,
) -> rusqlite::Result<Vec<Hit>> {
    let arithmetic = crate::lexical::fts5_arithmetic()?;
    let weights = ColumnWeights::ranked();
    let inverse = InverseFrequencies::of(corpus).map_err(refused)?;
    let mut results = Vec::new();
    for held in gathered.into_values() {
        let members = held.hit.members;
        if members & required != required || (optional != 0 && members & optional == 0) {
            continue;
        }
        let row = RowFrequencies::new(held.length, held.instances);
        let rank = bm25(&inverse, &row, weights, arithmetic).map_err(refused)?;
        results.push(Hit { rank, ..held.hit });
    }
    Ok(results)
}

/// The `SQLite` error a refused score answers, carrying the refusal as its source.
fn refused(refusal: ScoreRefusal) -> rusqlite::Error {
    rusqlite::Error::ToSqlConversionFailure(Box::new(refusal))
}

fn native_ranking(
    tx: &Connection,
    live: Live,
    query: &ParsedQuery,
    phase: QueryPhase,
    path: Option<&ProjectPath>,
) -> rusqlite::Result<Vec<Hit>> {
    let weights = crate::lexical::rank_weights();
    let mut sql = format!(
        "{}
        SELECT d.id,{PATH},d.identity,d.kind,{OFFSET},d.byte_length,
        bm25(repo_lexical_fts,{weights}) AS rank",
        live.with
    );
    for field in SearchableField::ALL {
        let isolated = crate::lexical::isolated_weights(field);
        let _ = write!(sql, ",bm25(repo_lexical_fts,{isolated})");
    }
    let _ = write!(
        sql,
        " FROM repo_lexical_fts
        CROSS JOIN repo_lexical_documents d
        {SERVED}
        AND repo_lexical_fts MATCH ?2 AND d.id=repo_lexical_fts.rowid
        AND (?3 IS NULL OR {PATH}=?3) ORDER BY rank,d.identity"
    );
    let mut stmt = tx.prepare_cached(&sql)?;
    stmt.query_map(
        params![live.key, query.render(phase), path.map(ProjectPath::as_str)],
        |row| {
            let mut fields = FieldSet::EMPTY;
            for (index, field) in SearchableField::ALL.into_iter().enumerate() {
                if row.get::<_, f64>(7 + index)? != 0.0 {
                    fields = fields.with(field);
                }
            }
            Ok(Hit {
                record: metadata(row)?,
                rank: row.get(6)?,
                fields,
                members: 0,
            })
        },
    )?
    .collect()
}

fn metadata(row: &rusqlite::Row<'_>) -> rusqlite::Result<LexicalDocumentRecord> {
    Ok(LexicalDocumentRecord {
        path: row.get(1)?,
        identity: row.get(2)?,
        kind: row.get(3)?,
        byte_offset: row.get(4)?,
        byte_length: row.get(5)?,
        name: None,
        qualified_name: None,
        identifier_terms: None,
        signature: None,
        documentation: None,
        file_content: None,
    })
}

// Match a phrase by intersecting its token postings on the same row, column, and starting
// offset. This preserves overlapping phrases ("a a" in "a a a"). A prefix widens only the
// final token of its member, exactly as SQLite's quoted-prefix syntax does. The words of a
// piece count at their offset in the document, so a phrase may begin in one piece and end in
// the next.
fn occurrences(live: Live, terms: Vec<String>, prefix: bool) -> (String, Vec<Value>) {
    let count = terms.len();
    let mut values = vec![Value::Integer(live.key)];
    let mut postings = Vec::with_capacity(count);
    let content = SearchableField::FileContent.column();
    for (position, term) in terms.into_iter().enumerate() {
        values.push(Value::Text(term));
        let param = values.len();
        let predicate = if prefix && position + 1 == count {
            // Valid UTF-8 text sorts before a trailing FF byte under SQLite's BINARY collation.
            format!("term>=?{param} AND term<(?{param} || X'FF')")
        } else {
            format!("term=?{param}")
        };
        postings.push(format!(
            "SELECT doc,col,offset-{position} AS start FROM repo_lexical_words WHERE {predicate}
            UNION ALL
            SELECT s.document,'{content}',s.first_token+w.offset-{position}
            FROM repo_lexical_piece_words w CROSS JOIN repo_lexical_pieces s CROSS JOIN live
            WHERE {predicate} AND s.piece=w.doc AND live.lexical=s.projection"
        ));
    }
    let mut sql = format!(
        "{}, postings AS ({})",
        live.with,
        postings.join(" UNION ALL ")
    );
    if count == 1 {
        sql.push_str(", occurrences AS (SELECT doc,col FROM postings)");
    } else {
        let _ = write!(
            sql,
            ", occurrences AS (SELECT doc,col FROM postings WHERE start>=0 GROUP BY doc,col,start HAVING count(*)={count})"
        );
    }
    sql.push_str(", frequencies AS (SELECT doc");
    for field in SearchableField::ALL {
        let c = field.column();
        let _ = write!(sql, ",sum(col='{c}') AS {c}");
    }
    let _ = write!(
        sql,
        " FROM occurrences GROUP BY doc)
        SELECT d.id,{PATH},d.identity,d.kind,{OFFSET},d.byte_length,d.tokens"
    );
    for field in SearchableField::ALL {
        let _ = write!(sql, ",f.{}", field.column());
    }
    let _ = write!(
        sql,
        " FROM frequencies f
        CROSS JOIN repo_lexical_documents d
        {SERVED} AND d.id=f.doc"
    );
    (sql, values)
}

// The corpus tokenizer uses SQLite's Unicode 6.1 tables. Tokenize just the bounded caller
// query with the same implementation, including its combining marks and case folding.
struct QueryTokenizer(Connection);
impl QueryTokenizer {
    fn new() -> rusqlite::Result<Self> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(&format!(
            "CREATE VIRTUAL TABLE query_text USING fts5(value, tokenize='{}');
            CREATE VIRTUAL TABLE query_words USING fts5vocab(query_text,'instance');",
            rift_ranking::CORPUS_TOKENIZER
        ))?;
        Ok(Self(db))
    }
    fn tokens(&self, text: &str) -> rusqlite::Result<Vec<String>> {
        self.0
            .execute("INSERT INTO query_text(value) VALUES(?1)", [text])?;
        let mut stmt = self
            .0
            .prepare_cached("SELECT term FROM query_words WHERE doc=?1 ORDER BY offset")?;
        stmt.query_map([self.0.last_insert_rowid()], |r| r.get(0))?
            .collect()
    }
}
