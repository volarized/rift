use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::OnceLock;

use rift_core::ProjectPath;
use rift_error::RiftError;
use rift_ranking::{
    BodyTerms, FieldSet, FileRowFrequencies, ParsedQuery, QUERY_PREFIX_ALPHANUMERIC_MIN,
    QueryPhase, SearchableField,
};
use rusqlite::{Connection, params, params_from_iter, types::Value};

use crate::lexical::{
    LexicalDocumentRecord, LexicalMatch, LexicalRanking, repository_lexical_match,
};
use crate::repository_generation::{RepositoryRead, RepositoryView};

// Filtering a missing or replaced projection before the window would resurrect a parent.
pub(super) const LIVE: &str = "WITH RECURSIVE ancestors(id,depth) AS (
    VALUES(?1,0) UNION ALL SELECT g.parent,a.depth+1 FROM ancestors a
    JOIN repo_generations g ON g.id=a.id WHERE g.parent IS NOT NULL
), ranked AS (
    SELECT p.path,p.lexical,row_number() OVER (PARTITION BY p.path ORDER BY a.depth) AS ordinal
    FROM ancestors a JOIN repo_paths p ON p.generation=a.id
), live AS MATERIALIZED (
    SELECT path,lexical FROM ranked WHERE ordinal=1 AND lexical IS NOT NULL
)";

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
        limit: u32,
    ) -> Result<LexicalRanking, RiftError> {
        self.pin_generation(generation)?
            .search_lexical(query, phase, path, limit)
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
        limit: u32,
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
            ranked(db, self.generation(), query, phase, path, limit)
        })?;
        let matches = rows
            .into_iter()
            .map(|hit| repository_lexical_match(&hit.record, hit.rank, hit.fields))
            .collect::<Result<_, _>>()?;
        Ok(LexicalRanking::from_probe(matches, limit))
    }

    /// Counts file rows and exact vocabulary entries in this snapshot.
    ///
    /// # Errors
    /// Returns a storage error if the vocabulary cannot be read.
    pub fn lexical_frequencies(&self, terms: &BodyTerms) -> Result<FileRowFrequencies, RiftError> {
        let population = format!(
            "{LIVE} SELECT v.file_rows,live.lexical FROM live
            JOIN repo_lexical_projections v ON v.id=live.lexical"
        );
        // Probe each candidate's postings by ID. Keep live membership in a set so
        // the query planner cannot scan every live projection for each candidate.
        let selected = "WITH matching AS MATERIALIZED (
                SELECT DISTINCT doc FROM repo_lexical_words
                WHERE term=?1 AND col='file_content'
            ) SELECT matching.doc,d.projection FROM matching
            CROSS JOIN repo_lexical_documents d WHERE d.id=matching.doc";
        self.read("read generation term frequencies", |db| {
            let mut population = db.prepare_cached(&population)?;
            let mut live = HashSet::new();
            let mut rows = 0_u64;
            let projections = population.query_map([self.generation()], |row| {
                Ok((count_row(row)?, row.get::<_, i64>(1)?))
            })?;
            for entry in projections {
                let (count, projection) = entry?;
                rows = rows
                    .checked_add(count)
                    .ok_or(rusqlite::Error::InvalidQuery)?;
                live.insert(projection);
            }

            let mut statement = db.prepare_cached(selected)?;
            let mut counts = Vec::new();
            let mut visible = HashSet::new();
            for term in terms.iter() {
                visible.clear();
                let postings = statement.query_map([term], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                })?;
                for posting in postings {
                    let (id, projection) = posting?;
                    if live.contains(&projection) {
                        visible.insert(id);
                    }
                }
                let count =
                    u64::try_from(visible.len()).map_err(|_| rusqlite::Error::InvalidQuery)?;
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
/// row of each identity stands for it. The served check then runs once per identity: the
/// served file of each matched path is found through the path index, so no tree is
/// scanned, and a query that matches no history row reads nothing else. The best `?4`
/// rows are kept.
///
/// For each kept row the query then walks the retained commits that wrote its path, from
/// the row's own commit on. The newest of them whose version holds the identity is the
/// last version of the declaration, whether or not that version matches the query. The
/// first later commit that wrote the path replaced or removed it, and its position is the
/// last column. That walk reads only the kept rows' paths, through the path and commit
/// generation indexes.
fn history_query() -> String {
    let weights = crate::lexical::rank_weights();
    let mut sql = format!(
        "WITH RECURSIVE ancestors(id,depth) AS (
            VALUES(?1,0) UNION ALL SELECT g.parent,a.depth+1 FROM ancestors a
            JOIN repo_generations g ON g.id=a.id WHERE g.parent IS NOT NULL
        ), matched AS (
            SELECT d.id,v.path,d.identity,d.kind,d.byte_offset,d.byte_length,
            bm25(repo_history_fts,{weights}) AS rank"
    );
    for (index, field) in SearchableField::ALL.into_iter().enumerate() {
        let isolated = crate::lexical::isolated_weights(field);
        let _ = write!(sql, ",bm25(repo_history_fts,{isolated}) AS field{index}");
    }
    let _ = write!(
        sql,
        ",c.position,v.generation,d.language,d.exact_kind,d.name,d.qualified_name,
            d.start,d.end,d.line
            FROM repo_history_fts
            CROSS JOIN repo_history_documents d
            CROSS JOIN repo_history_versions v
            CROSS JOIN repo_commits c
            WHERE repo_history_fts MATCH ?2 AND d.id=repo_history_fts.rowid
            AND v.id=d.version AND (?3 IS NULL OR v.path=?3)
            AND c.generation=v.generation AND c.scope={SCOPE}
        ), newest AS MATERIALIZED (
            SELECT * FROM (
                SELECT *,row_number() OVER (PARTITION BY identity ORDER BY position DESC) AS ordinal
                FROM matched
            ) WHERE ordinal=1
        ), served AS MATERIALIZED (
            SELECT path,lexical FROM (
                SELECT p.path,p.lexical,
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
            ORDER BY n.rank,n.identity LIMIT ?4
        ), written AS MATERIALIZED (
            SELECT k.identity,w.position,EXISTS(
                SELECT 1 FROM repo_history_versions v
                JOIN repo_history_documents d ON d.version=v.id
                WHERE v.generation=p.generation AND v.path=p.path AND d.identity=k.identity
            ) AS holds
            FROM kept k
            JOIN repo_paths p ON p.path=k.path
            JOIN repo_commits w ON w.generation=p.generation
            WHERE w.scope={SCOPE} AND w.position>k.position
        )
        SELECT k.*,(
            SELECT min(r.position) FROM written r WHERE r.identity=k.identity
            AND r.position>coalesce((
                SELECT max(h.position) FROM written h WHERE h.identity=k.identity AND h.holds
            ),k.position)
        ) AS replaced
        FROM kept k ORDER BY k.rank,k.identity"
    );
    sql
}

impl RepositoryRead {
    /// Ranks symbol rows that retained commit generations hold and this snapshot does not
    /// serve, best first, at most `limit` of them.
    ///
    /// Matching rows group by identity, and the row of the newest generation that
    /// published one stands for the group. An identity this snapshot serves is left out.
    /// Each answer names the newest retained commit whose tree still held the
    /// declaration, whether or not that version matches the query. The grouping, the limit
    /// and the last revision run in the store, so a search reads at most `limit` rows out
    /// of it.
    ///
    /// # Errors
    /// Returns an error for an unreadable index or invalid full-text expression.
    pub fn search_history(
        &self,
        query: &ParsedQuery,
        phase: QueryPhase,
        path: Option<&ProjectPath>,
        limit: u32,
    ) -> Result<Vec<HistoryMatch>, RiftError> {
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let sql = HISTORY_QUERY.get_or_init(history_query);
        let rows = self.read("search retained history rows", |db| {
            let mut stmt = db.prepare_cached(sql)?;
            let kept = stmt
                .query_map(
                    params![
                        self.generation(),
                        query.render(phase),
                        path.map(ProjectPath::as_str),
                        i64::from(limit)
                    ],
                    |row| {
                        let mut fields = FieldSet::EMPTY;
                        for (index, field) in SearchableField::ALL.into_iter().enumerate() {
                            if row.get::<_, f64>(7 + index)? != 0.0 {
                                fields = fields.with(field);
                            }
                        }
                        let column = 7 + SearchableField::ALL.len();
                        let replaced = row.as_ref().column_count() - 1;
                        Ok((
                            Hit {
                                record: metadata(row)?,
                                rank: row.get(6)?,
                                fields,
                                members: 0,
                            },
                            row.get::<_, Option<i64>>(replaced)?,
                            row.get::<_, i64>(column + 1)?,
                            stored_declaration(row, column + 2)?,
                        ))
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if kept.is_empty() {
                return Ok(Vec::new());
            }
            // Retained commits by position, read once for the rows that are returned.
            let retained = db
                .prepare_cached(&format!(
                    "SELECT position,oid FROM repo_commits WHERE scope={SCOPE} ORDER BY position"
                ))?
                .query_map([self.generation()], |row| Ok((row.get(0)?, row.get(1)?)))?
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
        let offset = |value: u64| i64::try_from(value).map_err(|_| rusqlite::Error::InvalidQuery);
        let bytes = self.read("read history declaration text", |db| {
            db.prepare_cached(
                "SELECT substr(CAST(s.bytes AS BLOB),?3+1,?4-?3) FROM repo_paths p
                 JOIN repo_payloads s ON s.digest=p.source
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

fn count_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<u64> {
    u64::try_from(row.get::<_, i64>(0)?).map_err(|_| rusqlite::Error::InvalidQuery)
}

struct Hit {
    record: LexicalDocumentRecord,
    rank: f64,
    fields: FieldSet,
    members: u32,
}

fn ranked(
    tx: &Connection,
    generation: i64,
    query: &ParsedQuery,
    phase: QueryPhase,
    path: Option<&ProjectPath>,
    limit: u32,
) -> rusqlite::Result<Vec<Hit>> {
    let (documents, tokens, complete): (f64, f64, bool) = tx.query_row(
        &format!(
            "{LIVE}
        SELECT coalesce(sum(v.documents),0),coalesce(sum(v.tokens),0),
        coalesce(sum(v.documents),0)=(SELECT count(*) FROM repo_lexical_documents)
        FROM live JOIN repo_lexical_projections v ON v.id=live.lexical"
        ),
        [generation],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if tokens == 0.0 {
        return Ok(Vec::new());
    }
    if complete {
        // A posting belongs to one path and identity. Only one projection is live per
        // path, so equal posting and document counts prove the entire corpus is live.
        return native_ranking(tx, generation, query, phase, path, limit);
    }
    let average = tokens / documents;
    let tokenizer = QueryTokenizer::new()?;
    let arithmetic = Bm25Arithmetic::sqlite(&tokenizer.0)?;
    let mut members: Vec<_> = query.members().iter().enumerate().collect();
    if phase == QueryPhase::Broad {
        // The native broad expression puts required phrases before its term alternation.
        members.sort_by_key(|(_, member)| !member.is_phrase());
    }
    let mut required = 0u32;
    let mut optional = 0u32;
    let mut hits = HashMap::<i64, Hit>::new();
    for (index, member) in members {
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
        let (sql, values) = occurrences(generation, terms, prefix);
        let mut stmt = tx.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(values))?;
        let mut matched = Vec::new();
        let mut frequency = 0.0;
        while let Some(row) = rows.next()? {
            frequency += 1.0;
            if let Some(path) = path
                && row.get_ref(1)?.as_str()? != path.as_str()
            {
                continue;
            }
            let id: i64 = row.get(0)?;
            if let std::collections::hash_map::Entry::Vacant(entry) = hits.entry(id) {
                entry.insert(Hit {
                    record: metadata(row)?,
                    rank: 0.0,
                    fields: FieldSet::EMPTY,
                    members: 0,
                });
            }
            let hit = hits.get_mut(&id).expect("row was admitted");
            hit.members |= mask;
            let length: f64 = row.get(6)?;
            let mut weight = 0.0;
            for (position, field) in SearchableField::ALL.iter().enumerate() {
                let count: f64 = row.get(7 + position)?;
                if count != 0.0 {
                    hit.fields = hit.fields.with(*field);
                    weight += count * field.rank_weight();
                }
            }
            matched.push((id, weight, length));
        }
        let idf = ((documents - frequency + 0.5) / (frequency + 0.5)).ln();
        let idf = if idf <= 0.0 { 1.0e-6 } else { idf };
        for (id, weight, length) in matched {
            let hit = hits.get_mut(&id).expect("member matched this row");
            // Same operation order as SQLite's fts5Bm25Function, including fractional weights.
            hit.rank = arithmetic.score(hit.rank, idf, weight, length, average);
        }
    }
    let mut results: Vec<_> = hits
        .into_values()
        .filter(|hit| {
            hit.members & required == required && (optional == 0 || hit.members & optional != 0)
        })
        .collect();
    let order = |a: &Hit, b: &Hit| {
        a.rank
            .total_cmp(&b.rank)
            .then_with(|| a.record.identity.cmp(&b.record.identity))
    };
    let probe = usize::try_from(limit)
        .unwrap_or(usize::MAX)
        .saturating_add(1);
    if results.len() > probe {
        results.select_nth_unstable_by(probe, order);
        results.truncate(probe);
    }
    results.sort_unstable_by(order);
    Ok(results)
}

// The C compiler which built SQLite may fuse the denominator multiply-add or the
// accumulator. Detect both independently using the same FTS5 binary as this query.
// This preserves rank ties across compilers without choosing arithmetic by CPU name.
#[derive(Clone, Copy)]
struct Bm25Arithmetic {
    denominator_fused: bool,
    accumulation_fused: bool,
}

impl Bm25Arithmetic {
    fn sqlite(db: &Connection) -> rusqlite::Result<Self> {
        static ARITHMETIC: OnceLock<Bm25Arithmetic> = OnceLock::new();
        if let Some(value) = ARITHMETIC.get() {
            return Ok(*value);
        }
        // 14 and 9 tokens give an average of 11.5. At those lengths each multiply-add
        // produces a different final bit in its fused and separately rounded forms.
        db.execute("INSERT INTO query_text(value) VALUES('x z z z z z z z z z z z a a'),('b b b b b b b b b')",[])?;
        let probe = |expr| {
            db.query_row(
                "SELECT bm25(query_text) FROM query_text WHERE query_text MATCH ?1",
                [expr],
                |row| row.get::<_, f64>(0),
            )
        };
        let first = probe("x")?;
        let both = probe("x AND z")?;
        let mut value = Self {
            denominator_fused: true,
            accumulation_fused: false,
        };
        value.denominator_fused =
            first.to_bits() == value.score(0.0, 1.0e-6, 1.0, 14.0, 11.5).to_bits();
        value.accumulation_fused = true;
        value.accumulation_fused =
            both.to_bits() == value.score(first, 1.0e-6, 11.0, 14.0, 11.5).to_bits();
        let _ = ARITHMETIC.set(value);
        Ok(value)
    }
    fn score(self, previous: f64, idf: f64, weight: f64, length: f64, average: f64) -> f64 {
        let normalization = 0.25 + 0.75 * length / average;
        let denominator = if self.denominator_fused {
            1.2f64.mul_add(normalization, weight)
        } else {
            weight + 1.2 * normalization
        };
        let contribution = (weight * 2.2) / denominator;
        if self.accumulation_fused {
            (-idf).mul_add(contribution, previous)
        } else {
            previous - idf * contribution
        }
    }
}

fn native_ranking(
    tx: &Connection,
    generation: i64,
    query: &ParsedQuery,
    phase: QueryPhase,
    path: Option<&ProjectPath>,
    limit: u32,
) -> rusqlite::Result<Vec<Hit>> {
    let weights = crate::lexical::rank_weights();
    let mut sql = format!(
        "{LIVE}
        SELECT d.id,live.path,d.identity,d.kind,d.byte_offset,d.byte_length,
        bm25(repo_lexical_fts,{weights}) AS rank"
    );
    for field in SearchableField::ALL {
        let isolated = crate::lexical::isolated_weights(field);
        let _ = write!(sql, ",bm25(repo_lexical_fts,{isolated})");
    }
    sql.push_str(
        " FROM repo_lexical_fts
        CROSS JOIN repo_lexical_documents d
        CROSS JOIN live
        WHERE repo_lexical_fts MATCH ?2 AND d.id=repo_lexical_fts.rowid AND live.lexical=d.projection
        AND (?3 IS NULL OR live.path=?3) ORDER BY rank,d.identity LIMIT ?4",
    );
    let mut stmt = tx.prepare_cached(&sql)?;
    stmt.query_map(
        params![
            generation,
            query.render(phase),
            path.map(ProjectPath::as_str),
            i64::from(limit) + 1
        ],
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
        digest: String::new(),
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
// final token of its member, exactly as SQLite's quoted-prefix syntax does.
fn occurrences(generation: i64, terms: Vec<String>, prefix: bool) -> (String, Vec<Value>) {
    let count = terms.len();
    let mut values = vec![Value::Integer(generation)];
    let mut postings = Vec::with_capacity(count);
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
            "SELECT doc,col,offset-{position} AS start FROM repo_lexical_words WHERE {predicate}"
        ));
    }
    let mut sql = format!("{LIVE}, postings AS ({})", postings.join(" UNION ALL "));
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
    sql.push_str(
        " FROM occurrences GROUP BY doc)
        SELECT d.id,live.path,d.identity,d.kind,d.byte_offset,d.byte_length,d.tokens",
    );
    for field in SearchableField::ALL {
        let _ = write!(sql, ",f.{}", field.column());
    }
    sql.push_str(
        " FROM frequencies f
        CROSS JOIN repo_lexical_documents d
        CROSS JOIN live WHERE d.id=f.doc AND d.projection=live.lexical",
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
