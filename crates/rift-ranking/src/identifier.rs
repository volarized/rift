//! Identifier splitting, the terms it derives, and the ranking a caller's
//! identifiers produce.
//!
//! Two jobs share one splitter. At publication time the splitter derives the
//! `identifier_terms` field, so `getUserName` is reachable by `user`. At query
//! time the same splitter decides whether a token buried in prose is an
//! identifier worth ranking, so "where is the `SearchHit` score set" reaches
//! `SearchHit` without the caller quoting it.
//!
//! The ranking this module produces is one input among several. It orders
//! identities by match class and never contributes a score that is later
//! merged with a fused one.

use std::collections::BTreeMap;

use crate::document::{DocumentIdentity, FieldSet, SearchableField};
use crate::fusion::{RankedIdentity, RankingInput, RankingInputKind};

/// Characters that continue an identifier token inside prose, beyond the
/// alphanumerics every language shares.
///
/// The colon is here for the qualifier a language spells `read::search`: a
/// caller naming a declaration by its qualified name must reach it, and
/// splitting the token at the separator would leave the container and the
/// name as two unrelated candidates.
const IDENTIFIER_JOINERS: [char; 4] = ['_', '.', '$', ':'];
/// The separators a qualified name is written with. A token carrying one is
/// the whole name, and its final segment is the short name inside it.
const QUALIFIER_SEPARATORS: [char; 2] = ['.', ':'];

/// How precisely a caller's identifier matched an indexed declaration.
///
/// Declaration order is precedence order: an identity keeps its best class.
#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum IdentifierMatchClass {
    /// The candidate equals the complete qualified name.
    QualifiedExact,
    /// The candidate equals the short declaration name.
    NameExact,
    /// The short declaration name starts with the candidate.
    NamePrefix,
    /// The qualified name carries the candidate somewhere else.
    Substring,
}

impl IdentifierMatchClass {
    /// The field the match was proved against, which the answer reports as the
    /// field that placed the hit.
    #[must_use]
    pub const fn field(self) -> SearchableField {
        match self {
            Self::QualifiedExact | Self::Substring => SearchableField::QualifiedName,
            Self::NameExact | Self::NamePrefix => SearchableField::Name,
        }
    }
}

/// One identifier match, ordered by original spelling and then match class.
///
/// An exact original name or qualified name precedes every normalized fallback.
/// The class retains the same field meaning for callers carrying lowercase candidates.
#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct IdentifierMatch {
    spelling: IdentifierSpelling,
    class: IdentifierMatchClass,
}

/// Whether equality preserves the spelling the caller supplied.
#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
enum IdentifierSpelling {
    Original,
    Normalized,
}

impl IdentifierMatch {
    /// The field comparison class, independent of original spelling preference.
    #[must_use]
    pub const fn class(self) -> IdentifierMatchClass {
        self.class
    }

    /// Whether the candidate equals an original name or qualified name.
    #[must_use]
    pub fn is_original_exact(self) -> bool {
        self.spelling == IdentifierSpelling::Original
    }
}

impl From<IdentifierMatchClass> for IdentifierMatch {
    fn from(class: IdentifierMatchClass) -> Self {
        Self {
            spelling: IdentifierSpelling::Normalized,
            class,
        }
    }
}

/// Classifies one candidate against names using case-insensitive comparison.
///
/// Original and lowercase candidates receive the same field comparison class.
/// Use [`identifier_match`] when ordering must prefer the caller's original spelling.
#[must_use]
pub fn match_class(
    candidate: &str,
    name: &str,
    qualified_name: &str,
) -> Option<IdentifierMatchClass> {
    identifier_match(candidate, name, qualified_name).map(IdentifierMatch::class)
}

/// Matches original names, retaining exact spelling preference and normalized fallback.
///
/// Equality with either original name precedes normalized matches. Within each
/// spelling, qualified equality, name equality, prefix, and substring retain their order.
#[must_use]
pub fn identifier_match(
    candidate: &str,
    name: &str,
    qualified_name: &str,
) -> Option<IdentifierMatch> {
    if candidate == qualified_name {
        return Some(IdentifierMatch {
            spelling: IdentifierSpelling::Original,
            class: IdentifierMatchClass::QualifiedExact,
        });
    }
    IdentifierMatcher::new(candidate).matches(name, qualified_name)
}

/// The names of one declaration, normalized once for every candidate they are compared with.
#[derive(Debug)]
pub struct DeclarationNames<'a> {
    name: &'a str,
    qualified_name: &'a str,
    normalized_name: String,
    normalized_qualified_name: String,
    /// The [`byte_set`] of the normalized qualified name.
    bytes: u64,
}

impl<'a> DeclarationNames<'a> {
    /// Borrows the original spellings and retains their Unicode lowercase comparison.
    #[must_use]
    pub fn new(name: &'a str, qualified_name: &'a str) -> Self {
        let normalized_qualified_name = qualified_name.to_lowercase();
        Self {
            name,
            qualified_name,
            normalized_name: name.to_lowercase(),
            bytes: byte_set(&normalized_qualified_name),
            normalized_qualified_name,
        }
    }
}

/// The bytes of `text`, those with the same remainder by 64 as one bit. A text holds another
/// one only if its set holds every bit of the other set.
fn byte_set(text: &str) -> u64 {
    text.bytes()
        .fold(0, |set, byte| set | (1_u64 << (byte % 64)))
}

/// Matches one original candidate across declarations, normalizing the candidate once.
#[derive(Debug)]
pub struct IdentifierMatcher<'a> {
    original: &'a str,
    normalized: String,
    /// The [`byte_set`] of the normalized candidate.
    bytes: u64,
}

impl<'a> IdentifierMatcher<'a> {
    /// Borrows the original spelling and retains its Unicode lowercase comparison.
    #[must_use]
    pub fn new(candidate: &'a str) -> Self {
        let normalized = candidate.to_lowercase();
        Self {
            original: candidate,
            bytes: byte_set(&normalized),
            normalized,
        }
    }

    /// Matches declaration names with original spelling before normalized fallback.
    #[must_use]
    pub fn matches(&self, name: &str, qualified_name: &str) -> Option<IdentifierMatch> {
        self.matches_names(&DeclarationNames::new(name, qualified_name))
    }

    /// Matches as [`Self::matches`] does, for names that many candidates are compared with.
    #[must_use]
    pub fn matches_names(&self, names: &DeclarationNames<'_>) -> Option<IdentifierMatch> {
        let class = if self.original == names.qualified_name {
            IdentifierMatchClass::QualifiedExact
        } else if self.original == names.name {
            if self.normalized == names.normalized_qualified_name {
                IdentifierMatchClass::QualifiedExact
            } else {
                IdentifierMatchClass::NameExact
            }
        } else {
            return self.normalized_class(names).map(IdentifierMatch::from);
        };
        Some(IdentifierMatch {
            spelling: IdentifierSpelling::Original,
            class,
        })
    }

    /// Classifies the lowercase spellings.
    fn normalized_class(&self, names: &DeclarationNames<'_>) -> Option<IdentifierMatchClass> {
        let candidate = self.normalized.as_str();
        if names.normalized_qualified_name == candidate {
            return Some(IdentifierMatchClass::QualifiedExact);
        }
        if names.normalized_name == candidate {
            return Some(IdentifierMatchClass::NameExact);
        }
        if names.normalized_name.starts_with(candidate) {
            return Some(IdentifierMatchClass::NamePrefix);
        }
        // Most names lack a byte of the candidate, which costs less to see than a text search.
        let possible = self.bytes & !names.bytes == 0;
        (possible && names.normalized_qualified_name.contains(candidate))
            .then_some(IdentifierMatchClass::Substring)
    }
}

/// One identifier a caller's query carried, and where it sat.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IdentifierCandidate {
    text: String,
    position: usize,
}

impl IdentifierCandidate {
    /// The candidate with its original spelling.
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The candidate's place in the query, counting from the front. Two
    /// identities matching at one class order by the earlier candidate.
    #[must_use]
    pub const fn position(&self) -> usize {
        self.position
    }
}

/// Extracts every identifier a query carries, best first.
///
/// Four shapes qualify, in this order:
///
/// 1. the whole query, when it is one identifier-shaped token;
/// 2. a qualified name embedded in prose, spelled with `.` or `::`, together
///    with its final segment;
/// 3. a token that splits into more than one word: snake case, camel case,
///    Pascal case, or an acronym run.
/// 4. a token with a distinct case spelling elsewhere in the query, including
///    the final segment of a qualified name.
///
/// A plain prose word with no case counterpart contributes nothing: it reaches
/// the full-text ranking through its own input, and adding it here would rank
/// every declaration whose qualified name happens to carry it.
#[must_use]
pub fn identifier_candidates(query: &str) -> Vec<IdentifierCandidate> {
    let mut candidates: Vec<IdentifierCandidate> = Vec::new();
    let trimmed = query.trim();
    if is_identifier_shaped(trimmed) {
        push_candidate(&mut candidates, trimmed);
    }
    for token in trimmed.split(|character: char| !is_identifier_character(character)) {
        let token = token.trim_matches(|character| IDENTIFIER_JOINERS.contains(&character));
        if token.is_empty() {
            continue;
        }
        if token.contains(QUALIFIER_SEPARATORS) {
            push_candidate(&mut candidates, token);
            if let Some(segment) = token.rsplit(QUALIFIER_SEPARATORS).next() {
                push_candidate(&mut candidates, segment);
            }
            continue;
        }
        if split_identifier_words(token).len() > 1 || has_case_counterpart(trimmed, token) {
            push_candidate(&mut candidates, token);
        }
    }
    candidates
}

/// Whether another query token or qualified-name final segment differs only in case.
///
/// No tokens are retained beside the candidates. Parsed queries bound this scan at
/// [`crate::QUERY_BYTES_MAX`] bytes.
fn has_case_counterpart(query: &str, token: &str) -> bool {
    let normalized = token.to_lowercase();
    query
        .split(|character: char| !is_identifier_character(character))
        .map(|other| other.trim_matches(|character| IDENTIFIER_JOINERS.contains(&character)))
        .filter_map(|other| other.rsplit(QUALIFIER_SEPARATORS).next())
        .any(|other| other != token && other.to_lowercase() == normalized)
}

/// Appends one original spelling, keeping its first candidate position.
fn push_candidate(candidates: &mut Vec<IdentifierCandidate>, value: &str) {
    let text = value.to_owned();
    if text.is_empty() || candidates.iter().any(|held| held.text == text) {
        return;
    }
    let position = candidates.len();
    candidates.push(IdentifierCandidate { text, position });
}

/// Whether the whole value is one identifier token: no whitespace, at least
/// one alphanumeric, and nothing outside the identifier character class.
fn is_identifier_shaped(value: &str) -> bool {
    !value.is_empty()
        && value.chars().any(char::is_alphanumeric)
        && value.chars().all(is_identifier_character)
}

/// Whether one character continues an identifier token.
fn is_identifier_character(character: char) -> bool {
    character.is_alphanumeric() || IDENTIFIER_JOINERS.contains(&character)
}

/// Splits an identifier into words on case boundaries and non-alphanumeric
/// separators, preserving each word's original casing.
///
/// Three boundaries cut a word: a separator, a lowercase or digit followed by
/// an uppercase letter (`getUser`), and an uppercase run whose last letter
/// starts a new word (`HTTPServer` splits into `HTTP` and `Server`). A digit
/// stays attached to the letters before it, so `utf8_decode` splits into
/// `utf8` and `decode`.
#[must_use]
pub fn split_identifier_words(name: &str) -> Vec<String> {
    let characters: Vec<char> = name.chars().collect();
    let mut words = Vec::new();
    let mut current = String::new();
    for (index, character) in characters.iter().copied().enumerate() {
        if !character.is_alphanumeric() {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        if let Some(previous) = current.chars().next_back()
            && starts_word(previous, character, characters.get(index + 1).copied())
        {
            words.push(std::mem::take(&mut current));
        }
        current.push(character);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// Whether `character` opens a new word after `previous`, with `next` the
/// character that follows it.
///
/// `previous` is the last character the word already holds, so the caller has
/// already established that the run of alphanumerics continues here.
fn starts_word(previous: char, character: char, next: Option<char>) -> bool {
    character.is_uppercase()
        && (previous.is_lowercase()
            || previous.is_numeric()
            || next.is_some_and(char::is_lowercase))
}

/// Derives the `identifier_terms` field from the names a document carries.
///
/// Each source splits into words, every word lowercases, and duplicates drop.
/// A word equal to any of the sources drops too, not merely the one it came
/// from: `search` split out of `read::search` is the word `name` already
/// holds, and a term sitting in `name`, in `qualified_name`, and here would be
/// counted three times over in one document's frequency.
#[must_use]
pub fn identifier_terms<'a>(sources: impl IntoIterator<Item = &'a str>) -> String {
    let sources: Vec<&str> = sources.into_iter().collect();
    // The comparison is against every source's own whole spelling, not just the
    // one a word came from. Splitting still reads the original casing, because
    // the case boundary is what produces the word.
    let spelled: Vec<String> = sources.iter().map(|source| source.to_lowercase()).collect();
    let mut terms: Vec<String> = Vec::new();
    for source in &sources {
        for word in split_identifier_words(source) {
            let word = word.to_lowercase();
            if spelled.contains(&word) || terms.contains(&word) {
                continue;
            }
            terms.push(word);
        }
    }
    terms.join(" ")
}

/// Accumulates the best identifier match and candidate position for each identity.
///
/// An identity that matched several candidates appears once. Ordering is by
/// original spelling, class, candidate position, then identity, so two
/// runs over the same corpus produce the same order.
#[derive(Clone, Debug, Default)]
pub struct IdentifierRanking {
    best: BTreeMap<DocumentIdentity, Placement>,
}

/// The best evidence one identity accumulated.
#[derive(Clone, Copy, Debug)]
struct Placement {
    matched: IdentifierMatch,
    position: usize,
    fields: FieldSet,
}

impl IdentifierRanking {
    /// An empty ranking.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records that `identity` matched `candidate` at `class`.
    ///
    /// A better class replaces what is held; an equal class keeps the earlier
    /// candidate. Either way the field that proved the match joins the
    /// identity's field set, because the answer reports every field that
    /// placed a hit.
    pub fn observe(
        &mut self,
        identity: DocumentIdentity,
        class: IdentifierMatchClass,
        candidate: &IdentifierCandidate,
    ) {
        self.observe_match(identity, candidate.position(), class.into());
    }

    /// Records a match, retaining original spelling preference before candidate position.
    ///
    /// The best match determines placement, while all matching fields join the answer.
    pub fn observe_match(
        &mut self,
        identity: DocumentIdentity,
        position: usize,
        matched: IdentifierMatch,
    ) {
        let placement = Placement {
            matched,
            position,
            fields: FieldSet::of(matched.class().field()),
        };
        self.best
            .entry(identity)
            .and_modify(|held| held.absorb(placement))
            .or_insert(placement);
    }

    /// Whether no identity matched.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.best.is_empty()
    }

    /// Every matched identity in rank order.
    #[must_use]
    pub fn finish(self) -> Vec<RankedIdentity> {
        let mut placed: Vec<(DocumentIdentity, Placement)> = self.best.into_iter().collect();
        placed.sort_by(|left, right| {
            left.1
                .matched
                .cmp(&right.1.matched)
                .then(left.1.position.cmp(&right.1.position))
                .then(left.0.cmp(&right.0))
        });
        placed
            .into_iter()
            .map(|(identity, placement)| {
                RankedIdentity::new(identity, placement.fields)
                    .with_identifier_match(placement.matched)
            })
            .collect()
    }

    /// The ordered ranking as one fusion input.
    #[must_use]
    pub fn into_input(self) -> RankingInput {
        RankingInput::new(RankingInputKind::Identifier, self.finish())
    }
}

impl Placement {
    /// Keeps the preferred spelling and class, then the earlier candidate.
    /// Field sets union because every recorded field proved a match.
    fn absorb(&mut self, other: Self) {
        self.fields = self.fields.union(other.fields);
        if other.matched < self.matched
            || (other.matched == self.matched && other.position < self.position)
        {
            self.matched = other.matched;
            self.position = other.position;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DeclarationNames, IdentifierMatchClass, IdentifierMatcher, IdentifierRanking,
        identifier_candidates, identifier_match, identifier_terms, match_class,
        split_identifier_words,
    };
    use crate::document::{DocumentIdentity, SearchableField};

    fn identity(value: &str) -> DocumentIdentity {
        DocumentIdentity::new(value).expect("identity must be accepted")
    }

    fn candidate_texts(query: &str) -> Vec<String> {
        identifier_candidates(query)
            .into_iter()
            .map(|candidate| candidate.text().to_owned())
            .collect()
    }

    #[test]
    fn test_camel_case_splits_at_the_case_boundary() {
        assert_eq!(
            split_identifier_words("getUserName"),
            ["get", "User", "Name"]
        );
    }

    #[test]
    fn test_pascal_case_splits_at_the_case_boundary() {
        assert_eq!(split_identifier_words("SearchHit"), ["Search", "Hit"]);
    }

    #[test]
    fn test_an_acronym_run_splits_before_the_word_it_opens() {
        assert_eq!(split_identifier_words("HTTPServer"), ["HTTP", "Server"]);
        assert_eq!(
            split_identifier_words("parseJSONValue"),
            ["parse", "JSON", "Value"]
        );
    }

    #[test]
    fn test_a_whole_acronym_stays_one_word() {
        assert_eq!(split_identifier_words("HTTP"), ["HTTP"]);
    }

    #[test]
    fn test_snake_case_splits_on_its_separators() {
        assert_eq!(
            split_identifier_words("parse_config_file"),
            ["parse", "config", "file"]
        );
    }

    #[test]
    fn test_screaming_snake_case_splits_on_its_separators() {
        assert_eq!(split_identifier_words("MAX_VALUE"), ["MAX", "VALUE"]);
    }

    #[test]
    fn test_a_digit_stays_attached_to_the_letters_before_it() {
        assert_eq!(split_identifier_words("utf8_decode"), ["utf8", "decode"]);
    }

    #[test]
    fn test_a_digit_before_an_uppercase_letter_opens_a_word() {
        assert_eq!(split_identifier_words("utf8Decode"), ["utf8", "Decode"]);
    }

    #[test]
    fn test_a_unicode_case_boundary_splits() {
        assert_eq!(
            split_identifier_words("caf\u{e9}Menu"),
            ["caf\u{e9}", "Menu"]
        );
    }

    #[test]
    fn test_a_single_word_stays_one_word() {
        assert_eq!(split_identifier_words("identifier"), ["identifier"]);
    }

    #[test]
    fn test_an_empty_name_splits_into_nothing() {
        assert!(split_identifier_words("").is_empty());
    }

    #[test]
    fn test_derived_terms_drop_the_whole_spelling_they_came_from() {
        assert_eq!(identifier_terms(["SearchHit"]), "search hit");
    }

    #[test]
    fn test_derived_terms_drop_a_single_word_name_entirely() {
        assert_eq!(identifier_terms(["beacon"]), "");
    }

    #[test]
    fn test_derived_terms_deduplicate_across_sources() {
        assert_eq!(
            identifier_terms(["SearchHit", "search::SearchHit"]),
            "search hit",
            "the case boundary still produces the words; only a word another source \
             already spells whole is dropped"
        );
    }

    #[test]
    fn test_a_word_another_source_already_spells_whole_is_dropped() {
        assert_eq!(
            identifier_terms(["search", "read::search"]),
            "read",
            "the short name already sits in its own field; repeating it here would \
             count one term twice in the document's frequency"
        );
        assert_eq!(identifier_terms(["beacon", "crate::beacon"]), "crate");
        assert_eq!(identifier_terms(["run", "a::b::c::run"]), "a b c");
    }

    #[test]
    fn test_a_bare_identifier_query_is_its_own_candidate() {
        assert_eq!(candidate_texts("SearchHit"), ["SearchHit"]);
    }

    #[test]
    fn test_a_dotted_name_in_prose_contributes_the_name_and_its_final_segment() {
        let candidates = candidate_texts("what sets index.lexical.weight here");
        assert!(candidates.contains(&"index.lexical.weight".to_owned()));
        assert!(candidates.contains(&"weight".to_owned()));
    }

    #[test]
    fn test_a_camel_case_token_in_prose_is_a_candidate() {
        assert_eq!(
            candidate_texts("where is getUserName called"),
            ["getUserName"]
        );
    }

    #[test]
    fn test_a_snake_case_token_in_prose_is_a_candidate() {
        assert_eq!(candidate_texts("who calls parse_config"), ["parse_config"]);
    }

    #[test]
    fn test_a_plain_prose_word_is_no_candidate() {
        assert!(candidate_texts("where is the score set").is_empty());
    }

    #[test]
    fn every_identifier_is_a_candidate() {
        let query = (0..40)
            .map(|index| format!("someName{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(candidate_texts(&query).len(), 40);
    }

    #[test]
    fn test_a_repeated_spelling_contributes_one_candidate() {
        assert_eq!(candidate_texts("SearchHit and SearchHit"), ["SearchHit"]);
    }

    #[test]
    fn test_identifier_candidates_preserve_original_case_and_distinct_spellings() {
        // https://github.com/volarized/rift/issues/597
        assert_eq!(
            candidate_texts("SearchHit and searchHit and SearchHit"),
            ["SearchHit", "searchHit"]
        );
    }

    #[test]
    fn test_case_only_counterparts_are_candidates_beside_prose() {
        for (query, expected) in [
            (
                "find valueBeacon and valuebeacon here",
                ["valueBeacon", "valuebeacon"],
            ),
            (
                "find valuebeacon and valueBeacon here",
                ["valuebeacon", "valueBeacon"],
            ),
            ("find Foo and foo here", ["Foo", "foo"]),
            ("find foo and Foo here", ["foo", "Foo"]),
        ] {
            assert_eq!(candidate_texts(query), expected, "{query}");
        }
        assert!(candidate_texts("find foo and foo here").is_empty());
        assert!(candidate_texts("Find foo here").is_empty());
        assert_eq!(candidate_texts("pkg::Foo foo"), ["pkg::Foo", "Foo", "foo"]);
        assert_eq!(candidate_texts("foo pkg::Foo"), ["foo", "pkg::Foo", "Foo"]);
        let query = (0..40)
            .map(|index| format!("Name{index} name{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        let candidates = identifier_candidates(&query);
        assert_eq!(candidates.len(), 80);
        assert!(
            candidates
                .iter()
                .enumerate()
                .all(|(index, candidate)| candidate.position() == index)
        );
    }

    #[test]
    fn test_original_spelling_precedes_normalized_fallback_at_bound_one() {
        for spelling in ["SearchHit", "searchHit"] {
            let candidate = identifier_candidates(spelling).remove(0);
            let mut ranking = IdentifierRanking::new();
            for name in ["SearchHit", "searchHit"] {
                let matched =
                    identifier_match(candidate.text(), name, name).expect("the identifier matches");
                ranking.observe_match(identity(name), candidate.position(), matched);
            }
            assert_eq!(ranking.finish()[0].identity().as_str(), spelling);
        }
    }

    #[test]
    fn test_original_name_equality_precedes_normalized_qualified_equality() {
        let original = identifier_match("SearchHit", "SearchHit", "index::SearchHit")
            .expect("the identifier matches");
        let normalized = identifier_match("SearchHit", "searchhit", "searchhit")
            .expect("the identifier matches");
        assert!(original < normalized);
        assert_eq!(original.class(), IdentifierMatchClass::NameExact);
        assert_eq!(normalized.class(), IdentifierMatchClass::QualifiedExact);
    }

    #[test]
    fn test_identifier_matcher_preserves_original_spelling_and_class_order() {
        let identifier = IdentifierMatcher::new("SearchHit");
        for (name, qualified_name, class, original) in [
            (
                "SearchHit",
                "SearchHit",
                IdentifierMatchClass::QualifiedExact,
                true,
            ),
            (
                "SearchHit",
                "searchhit",
                IdentifierMatchClass::QualifiedExact,
                true,
            ),
            (
                "SearchHit",
                "index::SearchHit",
                IdentifierMatchClass::NameExact,
                true,
            ),
            (
                "searchhit",
                "searchhit",
                IdentifierMatchClass::QualifiedExact,
                false,
            ),
            (
                "SEARCHHIT",
                "index::SEARCHHIT",
                IdentifierMatchClass::NameExact,
                false,
            ),
            (
                "SearchHitExtra",
                "index::SearchHitExtra",
                IdentifierMatchClass::NamePrefix,
                false,
            ),
            (
                "Other",
                "SearchHit::Other",
                IdentifierMatchClass::Substring,
                false,
            ),
        ] {
            let matched = identifier
                .matches(name, qualified_name)
                .expect("the identifier matches");
            assert_eq!(matched.class(), class, "{name}: {qualified_name}");
            assert_eq!(
                matched.is_original_exact(),
                original,
                "{name}: {qualified_name}"
            );
            assert_eq!(
                identifier_match("SearchHit", name, qualified_name),
                Some(matched)
            );
        }
        assert_eq!(identifier.matches("Other", "index::Other"), None);
    }

    /// Names that are normalized once compare with every candidate as names given alone do, and
    /// a candidate is found anywhere in the qualified name, in any script.
    #[test]
    fn test_names_normalized_once_match_every_candidate_alike() {
        let qualified = "wärme::Relay::openPort_9";
        let names = DeclarationNames::new("openPort_9", qualified);
        for (candidate, class) in [
            (qualified, Some(IdentifierMatchClass::QualifiedExact)),
            ("openport_9", Some(IdentifierMatchClass::NameExact)),
            ("OPEN", Some(IdentifierMatchClass::NamePrefix)),
            ("ÄRME::relay", Some(IdentifierMatchClass::Substring)),
            ("_9", Some(IdentifierMatchClass::Substring)),
            ("", Some(IdentifierMatchClass::NamePrefix)),
            // Each byte of it stands in the name, but not in this order.
            ("tropnepo", None),
            ("openPort_8", None),
        ] {
            let matcher = IdentifierMatcher::new(candidate);
            let class_found = matcher.matches_names(&names);
            assert_eq!(
                class_found.map(super::IdentifierMatch::class),
                class,
                "{candidate}"
            );
            assert_eq!(
                class_found,
                matcher.matches("openPort_9", qualified),
                "{candidate}"
            );
        }
    }

    #[test]
    fn test_identifier_matcher_preserves_context_and_expansion_in_unicode_lowercase() {
        for (original, lowercase) in [("ΒΑΣΟΣ", "βασος"), ("İ", "i\u{307}")] {
            let matcher = IdentifierMatcher::new(original);
            let exact = matcher
                .matches(original, original)
                .expect("original qualified name");
            assert!(exact.is_original_exact());
            assert_eq!(exact.class(), IdentifierMatchClass::QualifiedExact);
            let fallback = matcher
                .matches(lowercase, lowercase)
                .expect("Unicode lowercase name");
            assert!(!fallback.is_original_exact());
            assert_eq!(fallback.class(), IdentifierMatchClass::QualifiedExact);
            assert!(exact < fallback);
            let qualified = format!("module::{original}");
            let name = IdentifierMatcher::new(lowercase)
                .matches(original, &qualified)
                .expect("Unicode lowercase short name");
            assert_eq!(name.class(), IdentifierMatchClass::NameExact);
            assert!(!name.is_original_exact());
        }
        assert_eq!(
            IdentifierMatcher::new("βασοσ").matches("ΒΑΣΟΣ", "ΒΑΣΟΣ"),
            None
        );
        assert_eq!(
            IdentifierMatcher::new("i")
                .matches("İ", "İ")
                .expect("expanded prefix")
                .class(),
            IdentifierMatchClass::NamePrefix
        );
    }

    #[test]
    fn test_original_spelling_precedes_earlier_normalized_candidate() {
        let candidates = identifier_candidates("SearchHit searchHit");
        let mut ranking = IdentifierRanking::new();
        for candidate in &candidates {
            let matched = identifier_match(candidate.text(), "searchHit", "searchHit")
                .expect("the identifier matches");
            ranking.observe_match(identity("later"), candidate.position(), matched);
        }
        let fallback = identifier_match("SearchHit", "SEARCHHIT", "SEARCHHIT")
            .expect("the identifier matches");
        ranking.observe_match(identity("earlier"), 0, fallback);
        assert_eq!(ranking.finish()[0].identity().as_str(), "later");
    }

    #[test]
    fn test_candidates_keep_qualified_camel_snake_and_unicode_spelling() {
        for spelling in [
            "index::SearchHit",
            "createProgram",
            "parse_config",
            "ÜberName",
        ] {
            let candidates = identifier_candidates(spelling);
            assert_eq!(candidates[0].text(), spelling);
            let matched =
                identifier_match(spelling, spelling, spelling).expect("the identifier matches");
            assert_eq!(matched.class(), IdentifierMatchClass::QualifiedExact);
            let lowercase = spelling.to_lowercase();
            let fallback =
                identifier_match(&lowercase, spelling, spelling).expect("the identifier matches");
            assert_eq!(fallback.class(), IdentifierMatchClass::QualifiedExact);
        }
        assert_eq!(match_class("ABSENT", "SearchHit", "index::SearchHit"), None);
        assert_eq!(
            match_class("SEARCH", "SearchHit", "index::SearchHit"),
            Some(IdentifierMatchClass::NamePrefix)
        );
        assert_eq!(
            match_class("INDEX", "SearchHit", "index::SearchHit"),
            Some(IdentifierMatchClass::Substring)
        );
    }

    #[test]
    fn test_parsed_query_retains_both_original_identifier_spellings() {
        let query = crate::ParsedQuery::parse("SearchHit and searchHit").expect("the query parses");
        let candidates = query.candidates();
        assert_eq!(
            candidates
                .iter()
                .map(super::IdentifierCandidate::text)
                .collect::<Vec<_>>(),
            ["SearchHit", "searchHit"]
        );
    }

    #[test]
    fn test_match_class_orders_qualified_exact_before_the_rest() {
        assert_eq!(
            match_class("read::search", "search", "read::search"),
            Some(IdentifierMatchClass::QualifiedExact)
        );
        assert_eq!(
            match_class("search", "search", "read::search"),
            Some(IdentifierMatchClass::NameExact)
        );
        assert_eq!(
            match_class("sea", "search", "read::search"),
            Some(IdentifierMatchClass::NamePrefix)
        );
        assert_eq!(
            match_class("read", "search", "read::search"),
            Some(IdentifierMatchClass::Substring)
        );
        assert_eq!(match_class("absent", "search", "read::search"), None);
    }

    #[test]
    fn test_each_match_class_names_the_field_that_proved_it() {
        assert_eq!(
            IdentifierMatchClass::QualifiedExact.field(),
            SearchableField::QualifiedName
        );
        assert_eq!(
            IdentifierMatchClass::NameExact.field(),
            SearchableField::Name
        );
        assert_eq!(
            IdentifierMatchClass::NamePrefix.field(),
            SearchableField::Name
        );
        assert_eq!(
            IdentifierMatchClass::Substring.field(),
            SearchableField::QualifiedName
        );
    }

    #[test]
    fn test_a_ranking_orders_by_class_then_position_then_identity() {
        let candidates = identifier_candidates("AlphaOne BetaTwo");
        let mut ranking = IdentifierRanking::new();
        ranking.observe(
            identity("c"),
            IdentifierMatchClass::NameExact,
            &candidates[1],
        );
        ranking.observe(
            identity("b"),
            IdentifierMatchClass::NameExact,
            &candidates[0],
        );
        ranking.observe(
            identity("a"),
            IdentifierMatchClass::Substring,
            &candidates[0],
        );
        ranking.observe(
            identity("d"),
            IdentifierMatchClass::NameExact,
            &candidates[0],
        );
        let ordered: Vec<String> = ranking
            .finish()
            .into_iter()
            .map(|entry| entry.identity().as_str().to_owned())
            .collect();
        assert_eq!(ordered, ["b", "d", "c", "a"]);
    }

    #[test]
    fn test_an_identity_keeps_its_best_class_and_unions_its_fields() {
        let candidates = identifier_candidates("AlphaOne BetaTwo");
        let mut ranking = IdentifierRanking::new();
        ranking.observe(
            identity("a"),
            IdentifierMatchClass::Substring,
            &candidates[1],
        );
        ranking.observe(
            identity("a"),
            IdentifierMatchClass::NameExact,
            &candidates[0],
        );
        let finished = ranking.finish();
        assert_eq!(finished.len(), 1);
        assert!(finished[0].fields().holds(SearchableField::Name));
        assert!(finished[0].fields().holds(SearchableField::QualifiedName));
    }

    #[test]
    fn test_a_ranking_keeps_every_identity() {
        let candidates = identifier_candidates("AlphaOne");
        let mut ranking = IdentifierRanking::new();
        for index in 0..5 {
            ranking.observe(
                identity(&format!("identity-{index}")),
                IdentifierMatchClass::NameExact,
                &candidates[0],
            );
        }
        assert_eq!(ranking.finish().len(), 5);
    }

    #[test]
    fn test_an_untouched_ranking_is_empty() {
        assert!(IdentifierRanking::new().is_empty());
    }
}
