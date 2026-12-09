//! FTS5's `bm25()` computed outside `SQLite`, from frequencies the reader supplies.
//!
//! FTS5 scores a row from the frequencies of the one table it runs in: how many rows the
//! table holds, how many tokens they hold together, and how many rows hold each phrase of
//! the expression. Two stores holding parts of one corpus therefore rank one row two ways,
//! and neither is the rank one store holding the whole corpus answers. [`bm25`] takes
//! those frequencies as inputs, so a reader can gather them from every store the corpus
//! spans and rank as one store would. A reader reads them from its stores; only
//! [`MatchPhrase::instances`], which tests use, counts them from text.
//!
//! The formula and its evaluation order are those of `fts5Bm25GetData` and
//! `fts5Bm25Function` in `SQLite`'s `sqlite3.c`, with the constants `k1` 1.2 and `b` 0.75.
//! For each phrase `p`, `f(p)` adds a column's weight once for every instance of `p` in
//! that column, `|D|` is the row's token count over every column (`xColumnSize(-1)`),
//! `avgdl` is the corpus token count over its row count, `N` is the corpus row count, and
//! `n(p)` the rows holding `p`:
//!
//! ```text
//! score  = -sum over p of IDF(p) * (f(p) * (k1 + 1)) / (f(p) + k1 * (1 - b + b * |D| / avgdl))
//! IDF(p) = ln((N - n(p) + 0.5) / (n(p) + 0.5)), or 1e-6 where that is not positive
//! ```
//!
//! The C compiler that built `SQLite` may evaluate the denominator's multiply-add, the
//! sum's multiply-add, or both as one fused operation. [`Bm25Arithmetic`] names which,
//! read from the two scores the linked FTS5 answers for [`BM25_PROBE_EXPRESSIONS`] over
//! [`BM25_PROBE_ROWS`], and the score is evaluated the same way.
//!
//! What is proven, and where. `rift-index` compares, bit for bit, the rank and every
//! isolated column score this scorer answers under the probed arithmetic with what the
//! linked FTS5's `bm25` answers, for every row of its fixture corpus that a fixed list of
//! rendered queries matches; the frequencies there are counted by splitting the fixture
//! with [`crate::tokenize`] and [`MatchPhrase::instances`], and the vocabulary table's
//! token total confirms that split. `rift-index` also compares the ranking a generation
//! spread over several projections answers through this scorer with native FTS5's
//! ranking of the same rows. Nothing proves other corpora, other expression forms, or a
//! `SQLite` build other than the one those tests link.
//!
//! Body matches score declaration spans by BM25 under constants of their own; this scorer
//! answers what the stored corpus ranking answers, so it keeps FTS5's.
//!
//! [`MatchExpression`] reads only the `MATCH` forms [`ParsedQuery::render`] writes:
//! double-quoted string literals, a `*` closing a literal as a prefix, `AND`, `OR`, and
//! parentheses. Under those forms every instance of a phrase in a matched row counts, so
//! the instances a reader supplies are all of them. A column filter, `NOT`, `NEAR`, `+`,
//! `^`, or a bare word changes which instances FTS5 counts or which phrases it numbers, so
//! an expression carrying one refuses with [`ScoreRefusal`].

use std::fmt;

use crate::document::{FieldSet, SearchableField};
use crate::query::{ParsedQuery, QueryPhase};
use crate::tokenizer::tokenize;

/// The searchable columns one row carries frequencies for, in [`SearchableField::ALL`] order.
const COLUMNS: usize = SearchableField::ALL.len();

/// FTS5's `bm25` term-frequency saturation.
const BM25_K1: f64 = 1.2;
/// FTS5's `bm25` length normalization against the corpus average.
const BM25_B: f64 = 0.75;
/// The inverse document frequency FTS5 substitutes when the computed value is zero or
/// negative, which happens once a phrase sits in half the rows or more.
const BM25_IDF_FLOOR: f64 = 1e-6;

/// The character that opens and closes an FTS5 string literal; doubled inside one, it
/// stands for itself.
const QUOTE: char = '"';
/// The character that, closing a string literal, makes its last token a prefix.
const PREFIX: char = '*';

/// The rows of the one-column table, built with the corpus tokenizer, whose scores
/// [`Bm25Arithmetic::probed`] reads. The first holds 14 tokens and the second 9, an
/// average of 11.5; at those lengths each multiply-add answers another last bit fused
/// than rounded twice.
pub const BM25_PROBE_ROWS: [&str; 2] = ["x z z z z z z z z z z z a a", "b b b b b b b b b"];
/// The expressions whose `bm25()` over [`BM25_PROBE_ROWS`] [`Bm25Arithmetic::probed`]
/// reads, in order. Each matches only the first row.
pub const BM25_PROBE_EXPRESSIONS: [&str; 2] = ["x", "x AND z"];
/// The tokens the first probe row holds.
const PROBE_FIRST_ROW_TOKENS: u64 = 14;
/// The tokens the probe rows hold together.
const PROBE_TOKENS: u64 = 23;
/// The probe rows.
const PROBE_ROW_COUNT: u64 = 2;
/// The instances of `z` in the first probe row; `x` holds one.
const PROBE_Z_INSTANCES: u32 = 11;

/// Why a score was not computed: FTS5 would answer a number this scorer cannot equal, or
/// none at all.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ScoreRefusal {
    /// The expression carries a form the query renderer never writes.
    UnrenderedForm {
        /// The expression as given.
        expression: String,
        /// The byte offset the form starts at.
        offset: usize,
    },
    /// A string literal opens and never closes.
    UnterminatedLiteral {
        /// The expression as given.
        expression: String,
    },
    /// The corpus holds no row or no token, so FTS5 ranks no row in it.
    EmptyCorpus,
    /// The row frequencies count another number of phrases than the corpus frequencies.
    PhraseCount {
        /// Phrases the corpus frequencies count.
        expected: usize,
        /// Phrases the row frequencies count.
        observed: usize,
    },
    /// The corpus frequencies name more rows holding a phrase than the corpus holds.
    HoldingPastRows {
        /// The phrase, numbered from zero in expression order.
        phrase: usize,
        /// Rows said to hold it.
        holding: u64,
        /// Rows the corpus holds.
        rows: u64,
    },
}

impl fmt::Display for ScoreRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnrenderedForm { expression, offset } => write!(
                formatter,
                "the expression {expression:?} carries a form the query renderer never writes at byte {offset}"
            ),
            Self::UnterminatedLiteral { expression } => write!(
                formatter,
                "the expression {expression:?} opens a string literal and never closes it"
            ),
            Self::EmptyCorpus => {
                formatter.write_str("the corpus holds no row or no token, so it ranks no row")
            }
            Self::PhraseCount { expected, observed } => write!(
                formatter,
                "the corpus frequencies count {expected} phrases but the row frequencies count {observed}"
            ),
            Self::HoldingPastRows {
                phrase,
                holding,
                rows,
            } => write!(
                formatter,
                "phrase {phrase} is held by {holding} rows of a corpus holding {rows}"
            ),
        }
    }
}

impl std::error::Error for ScoreRefusal {}

/// One phrase of a `MATCH` expression: the tokens a row must hold in sequence, the last
/// one as a prefix when the literal closed with `*`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MatchPhrase {
    tokens: Vec<String>,
    prefix: bool,
}

impl MatchPhrase {
    /// One string literal's phrase: its text split the way the corpus tokenizer splits it.
    #[must_use]
    pub fn new(text: &str, prefix: bool) -> Self {
        Self {
            tokens: tokenize(text),
            prefix,
        }
    }

    /// The tokens a row must hold in sequence, lowercase.
    #[must_use]
    pub fn tokens(&self) -> &[String] {
        &self.tokens
    }

    /// Whether the last token matches every token it starts.
    #[must_use]
    pub const fn is_prefix(&self) -> bool {
        self.prefix
    }

    /// How many instances of this phrase `tokens` holds, counted the way FTS5 counts them:
    /// every position the phrase starts at, overlapping instances included. A phrase of no
    /// token has no instance.
    #[must_use]
    pub fn instances(&self, tokens: &[String]) -> u64 {
        let Some((last, leading)) = self.tokens.split_last() else {
            return 0;
        };
        let held = tokens
            .windows(self.tokens.len())
            .filter(|window| {
                window.split_last().is_some_and(|(candidate, preceding)| {
                    preceding == leading
                        && if self.prefix {
                            candidate.starts_with(last.as_str())
                        } else {
                            candidate == last
                        }
                })
            })
            .count();
        u64::try_from(held).unwrap_or(u64::MAX)
    }
}

/// The phrases of one `MATCH` expression, in the order FTS5 numbers them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MatchExpression {
    phrases: Vec<MatchPhrase>,
}

impl MatchExpression {
    /// The phrases of `query`'s `phase` as [`ParsedQuery::render`] writes it, or `None`
    /// when the query carries no member.
    ///
    /// # Errors
    ///
    /// Returns [`ScoreRefusal`] when the rendered expression carries a form
    /// [`MatchExpression::parse`] refuses.
    pub fn rendered(query: &ParsedQuery, phase: QueryPhase) -> Result<Option<Self>, ScoreRefusal> {
        query
            .render(phase)
            .map(|expression| Self::parse(&expression))
            .transpose()
    }

    /// Reads the phrases of one rendered `MATCH` expression, left to right.
    ///
    /// Whitespace, `AND`, `OR`, and parentheses separate phrases and add none: which rows
    /// match depends on them, a matched row's score does not.
    ///
    /// # Errors
    ///
    /// Returns [`ScoreRefusal::UnrenderedForm`] at the first form the renderer never
    /// writes, a NUL included since it ends the expression `SQLite` reads, and
    /// [`ScoreRefusal::UnterminatedLiteral`] when a string literal never closes.
    pub fn parse(expression: &str) -> Result<Self, ScoreRefusal> {
        let unrendered = |offset| ScoreRefusal::UnrenderedForm {
            expression: expression.to_owned(),
            offset,
        };
        if let Some(offset) = expression.find('\0') {
            return Err(unrendered(offset));
        }
        let mut phrases = Vec::new();
        let mut offset = 0;
        while let Some(character) = expression[offset..].chars().next() {
            if is_separator(character) {
                offset += character.len_utf8();
                continue;
            }
            if character == QUOTE {
                let (text, length) = literal(&expression[offset..]).ok_or_else(|| {
                    ScoreRefusal::UnterminatedLiteral {
                        expression: expression.to_owned(),
                    }
                })?;
                offset += length;
                let prefix = expression[offset..].starts_with(PREFIX);
                if prefix {
                    offset += PREFIX.len_utf8();
                }
                phrases.push(MatchPhrase::new(&text, prefix));
                continue;
            }
            let rest = &expression[offset..];
            let word = rest
                .find(|next: char| is_separator(next) || next == QUOTE)
                .map_or(rest, |end| &rest[..end]);
            if !matches!(word, "AND" | "OR") {
                return Err(unrendered(offset));
            }
            offset += word.len();
        }
        Ok(Self { phrases })
    }

    /// The phrases, in the order FTS5 numbers them.
    #[must_use]
    pub fn phrases(&self) -> &[MatchPhrase] {
        &self.phrases
    }
}

/// Whether `character` separates the members of an expression without being one: the
/// whitespace FTS5's expression parser skips, and the parentheses that group.
const fn is_separator(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r' | '(' | ')')
}

/// The text of the string literal `rest` opens with and the bytes it spans, quotes
/// included, or `None` when it never closes.
fn literal(rest: &str) -> Option<(String, usize)> {
    let mut text = String::new();
    let mut characters = rest.char_indices().skip(1).peekable();
    while let Some((index, character)) = characters.next() {
        if character != QUOTE {
            text.push(character);
            continue;
        }
        if characters.next_if(|(_, next)| *next == QUOTE).is_some() {
            text.push(QUOTE);
            continue;
        }
        return Some((text, index + QUOTE.len_utf8()));
    }
    None
}

/// What a corpus holds, as `bm25` reads it: its rows, the tokens they hold together, and
/// the rows holding each phrase of one expression, in expression order. The ranked
/// counterpart of [`crate::FileRowFrequencies`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CorpusFrequencies {
    rows: u64,
    tokens: u64,
    rows_holding: Vec<u64>,
}

impl CorpusFrequencies {
    /// Names the row count, the token count over every row and column, and the rows holding
    /// each phrase, in expression order.
    #[must_use]
    pub fn new(rows: u64, tokens: u64, rows_holding: Vec<u64>) -> Self {
        Self {
            rows,
            tokens,
            rows_holding,
        }
    }

    /// How many rows the corpus holds: `bm25`'s `N`.
    #[must_use]
    pub const fn rows(&self) -> u64 {
        self.rows
    }

    /// How many tokens the corpus holds over every row and column.
    #[must_use]
    pub const fn tokens(&self) -> u64 {
        self.tokens
    }

    /// How many rows hold each phrase, in expression order: `bm25`'s `n(p)`.
    #[must_use]
    pub fn rows_holding(&self) -> &[u64] {
        &self.rows_holding
    }
}

/// What `bm25` reads of one corpus for one expression, computed once per query rather
/// than once per row: each phrase's inverse document frequency, floored the way FTS5
/// floors it, in expression order, and the corpus's average row length.
#[derive(Clone, Debug, PartialEq)]
pub struct InverseFrequencies {
    inverse: Vec<f64>,
    average: f64,
}

impl InverseFrequencies {
    /// Computes the inverse frequencies of `corpus` once, for every row a query scores.
    ///
    /// # Errors
    ///
    /// Returns [`ScoreRefusal::EmptyCorpus`] when the corpus holds no row or no token, and
    /// [`ScoreRefusal::HoldingPastRows`] when it names more rows holding a phrase than it
    /// holds.
    pub fn of(corpus: &CorpusFrequencies) -> Result<Self, ScoreRefusal> {
        if corpus.rows == 0 || corpus.tokens == 0 {
            return Err(ScoreRefusal::EmptyCorpus);
        }
        let inverse = corpus
            .rows_holding
            .iter()
            .enumerate()
            .map(|(phrase, &holding)| {
                let absent =
                    corpus
                        .rows
                        .checked_sub(holding)
                        .ok_or(ScoreRefusal::HoldingPastRows {
                            phrase,
                            holding,
                            rows: corpus.rows,
                        })?;
                let inverse = ((as_float(absent) + 0.5) / (as_float(holding) + 0.5)).ln();
                Ok(if inverse <= 0.0 {
                    BM25_IDF_FLOOR
                } else {
                    inverse
                })
            })
            .collect::<Result<Vec<_>, ScoreRefusal>>()?;
        Ok(Self {
            inverse,
            average: as_float(corpus.tokens) / as_float(corpus.rows),
        })
    }
}

/// What one row holds, as `bm25` reads it: its tokens over every column, and the
/// instances of each phrase of one expression in each column, in expression order: the
/// row's counterpart of [`CorpusFrequencies`], FTS5's phrase frequency per column.
/// Columns follow [`SearchableField::ALL`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RowFrequencies {
    length: u64,
    instances: Vec<[u64; COLUMNS]>,
}

impl RowFrequencies {
    /// Names the row's tokens over every column and each phrase's instances in each column.
    #[must_use]
    pub fn new(length: u64, instances: Vec<[u64; COLUMNS]>) -> Self {
        Self { length, instances }
    }

    /// The row's tokens over every column: `bm25`'s `|D|`, FTS5's `xColumnSize(-1)`.
    #[must_use]
    pub const fn length(&self) -> u64 {
        self.length
    }

    /// Each phrase's instances in each column, in expression order.
    #[must_use]
    pub fn instances(&self) -> &[[u64; COLUMNS]] {
        &self.instances
    }
}

/// The `bm25` weight of each column, in [`SearchableField::ALL`] order.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColumnWeights([f64; COLUMNS]);

impl ColumnWeights {
    /// The weights a row's rank runs under: each field's [`SearchableField::rank_weight`].
    #[must_use]
    pub fn ranked() -> Self {
        Self(SearchableField::ALL.map(SearchableField::rank_weight))
    }

    /// The weights that isolate one column: every weight zero except this field's, set to
    /// one.
    #[must_use]
    pub fn isolated(field: SearchableField) -> Self {
        Self(SearchableField::ALL.map(|declared| f64::from(u8::from(declared == field))))
    }
}

/// How the C compiler that built `SQLite` evaluated `fts5Bm25Function`'s two multiply-adds:
/// the denominator's `f(p) + k1 * normalization` and the sum's `score + IDF(p) * term`.
/// Each may be fused into one rounding or rounded twice, and the last bit of a score, and
/// with it a tie between two rows, depends on which.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Bm25Arithmetic {
    denominator_fused: bool,
    accumulation_fused: bool,
}

impl Bm25Arithmetic {
    /// Every multiply and add rounded on its own, as the C source spells it.
    pub const SEPARATE: Self = Self {
        denominator_fused: false,
        accumulation_fused: false,
    };

    /// The arithmetic that answers `scores`, the `bm25()` the linked FTS5 answers for each
    /// of [`BM25_PROBE_EXPRESSIONS`] over a one-column table holding [`BM25_PROBE_ROWS`],
    /// built with the corpus tokenizer and default weights. The denominator is read from
    /// the first score, where the sum adds to zero and cannot round; the sum from the
    /// second.
    #[must_use]
    pub fn probed(scores: [f64; 2]) -> Self {
        let mut arithmetic = Self {
            denominator_fused: true,
            accumulation_fused: false,
        };
        arithmetic.denominator_fused = arithmetic.probe()[0].to_bits() == scores[0].to_bits();
        arithmetic.accumulation_fused = true;
        arithmetic.accumulation_fused = arithmetic.probe()[1].to_bits() == scores[1].to_bits();
        arithmetic
    }

    /// The scores this arithmetic answers for the first probe row under each probe
    /// expression. One row of two holds each phrase, so both inverse frequencies floor.
    fn probe(self) -> [f64; 2] {
        let average = as_float(PROBE_TOKENS) / as_float(PROBE_ROW_COUNT);
        let length = as_float(PROBE_FIRST_ROW_TOKENS);
        let first = self.accumulate(0.0, BM25_IDF_FLOOR, 1.0, length, average);
        let both = self.accumulate(
            first,
            BM25_IDF_FLOOR,
            f64::from(PROBE_Z_INSTANCES),
            length,
            average,
        );
        [-first, -both]
    }

    /// Adds one phrase's term to `score`, in `fts5Bm25Function`'s order.
    fn accumulate(
        self,
        score: f64,
        inverse: f64,
        frequency: f64,
        length: f64,
        average: f64,
    ) -> f64 {
        let normalization = 1.0 - BM25_B + BM25_B * length / average;
        let denominator = if self.denominator_fused {
            BM25_K1.mul_add(normalization, frequency)
        } else {
            frequency + BM25_K1 * normalization
        };
        let term = (frequency * (BM25_K1 + 1.0)) / denominator;
        if self.accumulation_fused {
            inverse.mul_add(term, score)
        } else {
            score + inverse * term
        }
    }

    /// The score itself, evaluated in FTS5's order: each phrase's frequency adds a column's
    /// weight once per instance, column by column, the phrases sum in expression order,
    /// and the sum is negated.
    fn scored(
        self,
        corpus: &InverseFrequencies,
        row: &RowFrequencies,
        weights: ColumnWeights,
    ) -> f64 {
        let length = as_float(row.length);
        let mut score = 0.0;
        for (inverse, instances) in corpus.inverse.iter().zip(&row.instances) {
            let mut frequency = 0.0;
            for (weight, count) in weights.0.iter().zip(instances) {
                for _ in 0..*count {
                    frequency += weight;
                }
            }
            score = self.accumulate(score, *inverse, frequency, length, corpus.average);
        }
        -score
    }
}

/// One row's `bm25()` score under `weights`: negative, lower is better, the number FTS5
/// built with `arithmetic` answers for the row in a table whose frequencies `corpus` was
/// computed from.
///
/// # Errors
///
/// Returns [`ScoreRefusal::PhraseCount`] when `row` counts another number of phrases than
/// `corpus`.
pub fn bm25(
    corpus: &InverseFrequencies,
    row: &RowFrequencies,
    weights: ColumnWeights,
    arithmetic: Bm25Arithmetic,
) -> Result<f64, ScoreRefusal> {
    phrase_count(corpus, row)?;
    Ok(arithmetic.scored(corpus, row, weights))
}

/// One row scored the way the lexical statement scores it: its rank under
/// [`ColumnWeights::ranked`], and one hit score per column under that column's
/// [`ColumnWeights::isolated`] weights.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RowScores {
    rank: f64,
    hits: [f64; COLUMNS],
}

impl RowScores {
    /// Scores `row` against the corpus `corpus` was computed from, under `arithmetic`.
    ///
    /// # Errors
    ///
    /// Returns [`ScoreRefusal`] for the frequencies [`bm25`] refuses.
    pub fn of(
        corpus: &InverseFrequencies,
        row: &RowFrequencies,
        arithmetic: Bm25Arithmetic,
    ) -> Result<Self, ScoreRefusal> {
        phrase_count(corpus, row)?;
        Ok(Self {
            rank: arithmetic.scored(corpus, row, ColumnWeights::ranked()),
            hits: SearchableField::ALL
                .map(|field| arithmetic.scored(corpus, row, ColumnWeights::isolated(field))),
        })
    }

    /// The row's rank: negative, lower is better.
    #[must_use]
    pub const fn rank(&self) -> f64 {
        self.rank
    }

    /// The score under `field`'s isolated weights, as SQL `<column>_hit` reads it: zero
    /// when no phrase sits in that column.
    #[must_use]
    pub fn hit(&self, field: SearchableField) -> f64 {
        SearchableField::ALL
            .into_iter()
            .zip(self.hits)
            .find_map(|(declared, score)| (declared == field).then_some(score))
            .unwrap_or(0.0)
    }

    /// The columns that carried a phrase: those whose isolated score is not zero.
    #[must_use]
    pub fn fields(&self) -> FieldSet {
        SearchableField::ALL
            .into_iter()
            .zip(self.hits)
            .filter(|(_, score)| *score != 0.0)
            .map(|(field, _)| field)
            .collect()
    }
}

/// Refuses a row counting another number of phrases than the corpus frequencies.
fn phrase_count(corpus: &InverseFrequencies, row: &RowFrequencies) -> Result<(), ScoreRefusal> {
    let expected = corpus.inverse.len();
    let observed = row.instances.len();
    if expected == observed {
        Ok(())
    } else {
        Err(ScoreRefusal::PhraseCount { expected, observed })
    }
}

/// Widens a row or token count into the floating-point domain a score is computed in,
/// the same widening FTS5 applies to the same counts.
#[expect(
    clippy::cast_precision_loss,
    reason = "FTS5 widens the same counts to double the same way"
)]
const fn as_float(value: u64) -> f64 {
    value as f64
}

#[cfg(test)]
mod tests {
    use super::{
        BM25_PROBE_ROWS, Bm25Arithmetic, ColumnWeights, CorpusFrequencies, InverseFrequencies,
        MatchExpression, MatchPhrase, PROBE_FIRST_ROW_TOKENS, PROBE_ROW_COUNT, PROBE_TOKENS,
        PROBE_Z_INSTANCES, RowFrequencies, RowScores, ScoreRefusal, bm25,
    };
    use crate::document::{FieldSet, SearchableField};
    use crate::query::{ParsedQuery, QueryPhase};
    use crate::tokenizer::tokenize;

    fn expression(text: &str) -> MatchExpression {
        MatchExpression::parse(text).expect("the expression parses")
    }

    fn agree(computed: f64, expected: f64) {
        assert!(
            (computed - expected).abs() <= 1e-12 * expected.abs().max(1.0),
            "{computed} != {expected}"
        );
    }

    #[test]
    fn test_the_rendered_forms_parse_into_their_phrases_in_expression_order() {
        let parsed = expression("\"Beacon signal\" AND (\"send\"* OR \"fn\") \"say \"\"hi\"\"\"");
        let phrases: Vec<(Vec<&str>, bool)> = parsed
            .phrases()
            .iter()
            .map(|phrase| {
                (
                    phrase.tokens().iter().map(String::as_str).collect(),
                    phrase.is_prefix(),
                )
            })
            .collect();
        assert_eq!(
            phrases,
            [
                (vec!["beacon", "signal"], false),
                (vec!["send"], true),
                (vec!["fn"], false),
                (vec!["say", "hi"], false),
            ]
        );
    }

    #[test]
    fn test_a_parsed_query_renders_into_the_phrases_fts5_numbers() {
        let query =
            ParsedQuery::parse("\"beacon signal\" send listener").expect("the query parses");
        let broad = MatchExpression::rendered(&query, QueryPhase::Broad)
            .expect("the broad phase is scored")
            .expect("the query carries a member");
        let tokens: Vec<String> = broad
            .phrases()
            .iter()
            .map(|phrase| phrase.tokens().join(" "))
            .collect();
        assert_eq!(tokens, ["beacon signal", "send", "listener"]);
        assert!(!broad.phrases()[0].is_prefix());
        assert!(broad.phrases()[1].is_prefix());
    }

    #[test]
    fn test_a_form_the_renderer_never_writes_refuses_naming_where_it_starts() {
        for (text, offset) in [
            ("name : \"beacon\"", 0),
            ("\"beacon\" NOT \"signal\"", 9),
            ("NEAR(\"beacon\" \"signal\")", 0),
            ("beacon", 0),
            ("\"beacon\" + \"signal\"", 9),
            ("^\"beacon\"", 0),
            ("\"beacon\" and \"signal\"", 9),
            ("\"beacon\"\0", 8),
        ] {
            assert_eq!(
                MatchExpression::parse(text),
                Err(ScoreRefusal::UnrenderedForm {
                    expression: text.to_owned(),
                    offset,
                }),
                "{text}"
            );
        }
        assert_eq!(
            MatchExpression::parse("\"beacon"),
            Err(ScoreRefusal::UnterminatedLiteral {
                expression: "\"beacon".to_owned(),
            })
        );
    }

    #[test]
    fn test_instances_count_every_one_including_overlapping_ones_and_prefixes() {
        let text = tokenize("beacon beacon beacon beacons Beacon-signal");
        assert_eq!(MatchPhrase::new("beacon", false).instances(&text), 4);
        assert_eq!(MatchPhrase::new("beacon", true).instances(&text), 5);
        assert_eq!(MatchPhrase::new("beacon beacon", false).instances(&text), 2);
        assert_eq!(MatchPhrase::new("beacon sig", true).instances(&text), 1);
        assert_eq!(MatchPhrase::new("::", false).instances(&text), 0);
    }

    #[test]
    fn test_the_probe_constants_count_the_probe_rows() {
        let rows = BM25_PROBE_ROWS.map(tokenize);
        let lengths = rows
            .each_ref()
            .map(|row| u64::try_from(row.len()).expect("a probe row is short"));
        assert_eq!(lengths[0], PROBE_FIRST_ROW_TOKENS);
        assert_eq!(lengths.iter().sum::<u64>(), PROBE_TOKENS);
        assert_eq!(
            u64::try_from(rows.len()).expect("the probe is short"),
            PROBE_ROW_COUNT
        );
        let x = MatchPhrase::new("x", false);
        let z = MatchPhrase::new("z", false);
        assert_eq!(x.instances(&rows[0]), 1);
        assert_eq!(z.instances(&rows[0]), u64::from(PROBE_Z_INSTANCES));
        assert_eq!(x.instances(&rows[1]) + z.instances(&rows[1]), 0);
    }

    #[test]
    fn test_the_probe_tells_every_arithmetic_apart() {
        for denominator_fused in [false, true] {
            for accumulation_fused in [false, true] {
                let arithmetic = Bm25Arithmetic {
                    denominator_fused,
                    accumulation_fused,
                };
                assert_eq!(Bm25Arithmetic::probed(arithmetic.probe()), arithmetic);
            }
        }
    }

    #[test]
    fn test_the_score_follows_fts5_bm25_with_weighted_columns() {
        let row = RowFrequencies::new(20, vec![[1, 0, 0, 0, 1, 0], [0, 0, 0, 0, 2, 3]]);
        let corpus = CorpusFrequencies::new(10, 150, vec![2, 7]);
        assert_eq!(corpus.rows_holding(), [2, 7]);
        let inverse = InverseFrequencies::of(&corpus).expect("the corpus is ranked");
        let normalized = 1.2 * (1.0 - 0.75 + 0.75 * 20.0 / 15.0);
        let beacon_inverse = ((10.0_f64 - 2.0 + 0.5) / (2.0 + 0.5)).ln();
        let beacon_frequency = 10.0 + 1.5;
        let signal_frequency = 1.5 * 2.0 + 3.0;
        let beacon = beacon_inverse * beacon_frequency * 2.2 / (beacon_frequency + normalized);
        // Seven rows of ten hold `signal`, so its frequency floors.
        let signal = 1e-6 * signal_frequency * 2.2 / (signal_frequency + normalized);
        let separate = Bm25Arithmetic::SEPARATE;
        let rank =
            bm25(&inverse, &row, ColumnWeights::ranked(), separate).expect("the row is scored");
        agree(rank, -(beacon + signal));
        let scores = RowScores::of(&inverse, &row, separate).expect("the row is scored");
        assert_eq!(scores.rank().to_bits(), rank.to_bits());
        agree(
            scores.hit(SearchableField::Name),
            -(beacon_inverse * 2.2 / (1.0 + normalized)),
        );
        assert_eq!(
            scores.fields(),
            FieldSet::of(SearchableField::Name)
                .with(SearchableField::Documentation)
                .with(SearchableField::FileContent)
        );
    }

    #[test]
    fn test_every_arithmetic_answers_the_separate_score_to_rounding() {
        let row = RowFrequencies::new(20, vec![[1, 0, 0, 0, 1, 0], [0, 0, 0, 0, 2, 3]]);
        let corpus = CorpusFrequencies::new(10, 150, vec![2, 7]);
        let inverse = InverseFrequencies::of(&corpus).expect("the corpus is ranked");
        let weights = ColumnWeights::ranked();
        let separate =
            bm25(&inverse, &row, weights, Bm25Arithmetic::SEPARATE).expect("the row is scored");
        for denominator_fused in [false, true] {
            for accumulation_fused in [false, true] {
                let arithmetic = Bm25Arithmetic {
                    denominator_fused,
                    accumulation_fused,
                };
                let score = bm25(&inverse, &row, weights, arithmetic).expect("the row is scored");
                agree(score, separate);
            }
        }
    }

    #[test]
    fn test_frequencies_that_cannot_be_ranked_refuse() {
        let row = RowFrequencies::new(1, vec![[1, 0, 0, 0, 0, 0]]);
        let weights = ColumnWeights::ranked();
        let separate = Bm25Arithmetic::SEPARATE;
        let inverse = |rows_holding: Vec<u64>| {
            InverseFrequencies::of(&CorpusFrequencies::new(4, 9, rows_holding))
                .expect("the corpus is ranked")
        };
        assert_eq!(
            InverseFrequencies::of(&CorpusFrequencies::new(0, 0, vec![0])),
            Err(ScoreRefusal::EmptyCorpus)
        );
        assert_eq!(
            bm25(&inverse(Vec::new()), &row, weights, separate),
            Err(ScoreRefusal::PhraseCount {
                expected: 0,
                observed: 1,
            })
        );
        assert_eq!(
            bm25(
                &inverse(vec![1]),
                &RowFrequencies::new(1, Vec::new()),
                weights,
                separate,
            ),
            Err(ScoreRefusal::PhraseCount {
                expected: 1,
                observed: 0,
            })
        );
        assert_eq!(
            InverseFrequencies::of(&CorpusFrequencies::new(4, 9, vec![5])),
            Err(ScoreRefusal::HoldingPastRows {
                phrase: 0,
                holding: 5,
                rows: 4,
            })
        );
    }
}
