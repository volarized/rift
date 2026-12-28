//! `search` over a regex `pattern`: the files the trigram index selects are verified by the
//! pattern's matcher over the text the published index holds. Every match becomes one file
//! hit, and every declaration holding a match one symbol hit at its first match.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, TryLockError, TryLockResult};

use rayon::iter::{IntoParallelIterator as _, ParallelIterator as _};
use rift_core::ProjectPath;
use rift_core::line::{line_of, line_starts, without_ending};
use rift_error::{ErrorContext, ErrorValue, errors};
use rift_index::{
    PatternCandidate, PatternCandidates, SymbolMatch, TextSourceFile, WorkspaceIndex,
};
use rift_protocol::configuration::SearchConfiguration;
use rift_protocol::read::{
    MatchedField, ResultOrder, SEARCH_PATTERN_CHARS_MAX, SearchHit, SearchHitTarget, SearchParams,
    SearchParamsTarget, SearchResult, SearchScope, TextRange,
};
use rift_ranking::{IdentifierMatchClass, Pattern};

use super::{
    HitPayloads, SearchRows, SelectedPaths, StoreAnswer, build_symbol_hit, includes, order_hits,
    populate_symbol_lines, text_file_hit_target,
};
use crate::file_lines::FileLines;
use crate::read::{ReadService, RiftError, page, project_path};

/// The `[search]` bounds one `pattern` search runs under.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PatternBounds {
    compiled_bytes_max: usize,
    matches_max: u64,
}

impl PatternBounds {
    /// Most file matches one pattern search can return across the project and packages.
    pub const PATTERN_MATCHES_MAX: u64 = 200_000;

    #[cfg(test)]
    pub(super) const fn with_matches_max(mut self, maximum: u64) -> Self {
        self.matches_max = maximum;
        self
    }

    /// Checks the number of file matches before they become search hits.
    ///
    /// # Errors
    ///
    /// Returns `invalid_request` at the first match past the limit.
    pub fn check_matches(self, total: u64) -> Result<(), RiftError> {
        if total <= self.matches_max {
            return Ok(());
        }
        errors::server::read_invalid()
            .field("pattern")
            .violation(format!(
                "the pattern matches at least {} times. One search accepts at most {} matches. \
                 Use `:paths` to select fewer files or narrow the pattern",
                self.matches_max + 1,
                self.matches_max,
            ))
            .fail()
    }
}

impl From<&SearchConfiguration> for PatternBounds {
    /// The accepted `[search]` keys. Acceptance bounds each to its advertised range, so the
    /// narrowing conversions here only guard the platform's integer widths.
    fn from(search: &SearchConfiguration) -> Self {
        Self {
            matches_max: Self::PATTERN_MATCHES_MAX,
            compiled_bytes_max: usize::try_from(search.pattern_compiled_size.bytes())
                .unwrap_or(usize::MAX),
        }
    }
}

impl Default for PatternBounds {
    fn default() -> Self {
        Self::from(&SearchConfiguration::default())
    }
}

/// Why a `pattern` cannot stand beside a field the request also names: the fields that
/// select another result set, and the ones naming other files than those on disk.
/// `None` for a request naming no `pattern`.
pub(super) fn pattern_conflict(params: &SearchParams) -> Option<RiftError> {
    params.pattern.as_ref()?;
    let conflicts = [
        (
            params.query.is_some(),
            "`pattern` and `query` select different result sets",
        ),
        (
            params.traversal.is_some(),
            "a walk answers edges from one seed, and `pattern` answers text",
        ),
        (
            params.change.is_some(),
            "`change` answers changed symbols, and `pattern` answers text of the files on disk",
        ),
        (
            crate::read::is_git_revision(params.revision.as_ref()),
            "a pattern matches the files on disk alone; search a revision or the staged files \
             with `query`, or leave `revision` and `staged` out of the context",
        ),
    ];
    conflicts.into_iter().find_map(|(present, reason)| {
        present.then(|| {
            errors::server::read_invalid()
                .field("pattern")
                .violation(reason)
                .error()
        })
    })
}

/// The request's `pattern`, parsed and compiled under `bounds`, or `None` when it names
/// none.
///
/// # Errors
///
/// Returns `invalid_request` naming `pattern` for a pattern beside a field that selects
/// another result set or tree, for an empty pattern, one past
/// `SEARCH_PATTERN_CHARS_MAX` characters, the unit the schema's `maxLength` counts, one
/// that does not parse, and one whose matcher passes
/// the `[search]` key `pattern_compiled_size`; and `unsupported` for `target:
/// "documentation"`, since a documentation block carries no file text.
pub fn accepted_pattern(
    params: &SearchParams,
    bounds: PatternBounds,
) -> Result<Option<Pattern>, RiftError> {
    let Some(pattern) = params.pattern.as_deref() else {
        return Ok(None);
    };
    if let Some(conflict) = pattern_conflict(params) {
        return conflict.fail();
    }
    if params.target == SearchParamsTarget::Documentation {
        return errors::server::read_unsupported()
            .capability("pattern with target documentation")
            .fail();
    }
    match pattern.chars().count() {
        0 => {
            return errors::server::read_invalid()
                .field("pattern")
                .violation("empty")
                .fail();
        }
        characters if characters > SEARCH_PATTERN_CHARS_MAX => {
            return errors::server::read_invalid()
                .field("pattern")
                .violation(format!(
                    "{characters} characters exceeds the maximum {SEARCH_PATTERN_CHARS_MAX}"
                ))
                .fail();
        }
        _ => {}
    }
    Pattern::parse(pattern, bounds.compiled_bytes_max)
        .map(Some)
        .map_err(|error| error.with(ErrorContext::new("field", ErrorValue::display("pattern"))))
}

/// One file to verify: the index holding it, and the spans of it the trigram index
/// selected, or `None` for the whole file.
struct Candidate<'a> {
    owner: &'a WorkspaceIndex,
    file: &'a TextSourceFile,
    spans: Option<Vec<Range<usize>>>,
}

impl<'a> Candidate<'a> {
    /// `file` of `owner`, verified whole.
    const fn whole(owner: &'a WorkspaceIndex, file: &'a TextSourceFile) -> Self {
        Self {
            owner,
            file,
            spans: None,
        }
    }

    /// The spans to verify: the selected rows when every one of them sits on character
    /// boundaries inside the held text, the whole text otherwise. A stored row that
    /// disagrees with the held text is verified whole rather than trusted.
    fn spans(&self) -> Vec<Range<usize>> {
        let text = self.file.content();
        let whole = || std::iter::once(0..text.len()).collect();
        let Some(spans) = self.spans.as_ref() else {
            return whole();
        };
        let fits = |span: &Range<usize>| {
            span.start <= span.end
                && span.end <= text.len()
                && text.is_char_boundary(span.start)
                && text.is_char_boundary(span.end)
        };
        if spans.is_empty() || !spans.iter().all(fits) {
            return whole();
        }
        spans.clone()
    }

    fn matches<'p>(
        &self,
        pattern: &'p Pattern,
    ) -> impl Iterator<Item = Range<usize>> + use<'a, 'p> {
        let text = self.file.content();
        self.spans()
            .into_iter()
            .flat_map(move |span| pattern.matches(text, span))
    }

    fn path(&self) -> &'a ProjectPath {
        self.file.path()
    }
}

/// A stored row's span as offsets into the held text.
fn text_span(span: &Range<u64>) -> Range<usize> {
    let offset = |value: u64| usize::try_from(value).unwrap_or(usize::MAX);
    offset(span.start)..offset(span.end)
}

/// The hits of one verification pass.
struct Verification {
    target: SearchParamsTarget,
    payloads: HitPayloads,
    results: Vec<SearchHit>,
}

impl Verification {
    fn new(target: SearchParamsTarget, payloads: HitPayloads) -> Self {
        Self {
            target,
            payloads,
            results: Vec::new(),
        }
    }

    /// Records the matches `found` in one candidate, in their order.
    fn verified(
        &mut self,
        candidate: &Candidate<'_>,
        found: impl Iterator<Item = Range<usize>>,
    ) -> Result<(), RiftError> {
        let mut file = FileMatches::new(candidate);
        for matched in found {
            self.record(&mut file, &matched)?;
        }
        Ok(())
    }

    /// Records one match: a symbol hit the first time a declaration holds a match, and a
    /// file hit for the match itself.
    fn record(
        &mut self,
        file: &mut FileMatches<'_>,
        matched: &Range<usize>,
    ) -> Result<(), RiftError> {
        let start = u64::try_from(matched.start).unwrap_or(u64::MAX);
        let end = u64::try_from(matched.end).unwrap_or(u64::MAX);
        if self.target != SearchParamsTarget::File
            && let Some(hit) = file.declaration_hit(start, end, self.payloads)?
        {
            self.results.push(hit);
        }
        if self.target != SearchParamsTarget::Symbol {
            self.results.push(file.match_hit(start..end, self.payloads));
        }
        Ok(())
    }
}

/// One candidate's position and the byte ranges of its matches.
type CandidateMatches = (usize, Vec<Range<usize>>);

/// Held by the one search of the process that matches on several threads.
static SEVERAL_THREADS: Mutex<()> = Mutex::new(());

/// How many threads of the calling pool match one search's `candidates`, beside its hold on
/// `several`, which it keeps until they are done: half of them, one at least, and one alone
/// while another search holds `several`.
pub(super) fn matching_threads(
    several: &Mutex<()>,
    candidates: usize,
) -> (usize, TryLockResult<MutexGuard<'_, ()>>) {
    let held = several.try_lock();
    let threads = if matches!(held, Err(TryLockError::WouldBlock)) {
        1
    } else {
        (rayon::current_num_threads() / 2).clamp(1, candidates.max(1))
    };
    (threads, held)
}

/// The byte ranges of the matches in each candidate that holds one, beside the candidate's
/// position, in candidate order.
///
/// Half of the calling pool's threads look for them, one at least. While another search has
/// several, one thread does, so two searches leave threads for the reads beside them. Each
/// thread takes the next candidate when it is done with one.
/// They read held text alone: the hits, which read values the index builds once and shares,
/// are built after it by the caller's thread.
///
/// # Errors
///
/// Returns `read_cancelled` once `stopped` answers true before a candidate, or
/// `invalid_request` when the workers exceed the shared file match limit.
fn matches_in(
    candidates: &[Candidate<'_>],
    pattern: &Pattern,
    bounds: PatternBounds,
    stopped: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<CandidateMatches>, RiftError> {
    let next = AtomicUsize::new(0);
    let count = AtomicUsize::new(0);
    let (threads, several) = matching_threads(&SEVERAL_THREADS, candidates.len());
    let found = (0..threads)
        .into_par_iter()
        .map(|_| {
            let mut found = Vec::new();
            loop {
                let position = next.fetch_add(1, Ordering::Relaxed);
                let Some(candidate) = candidates.get(position) else {
                    return Ok(found);
                };
                bounds.check_matches(count.load(Ordering::Relaxed) as u64)?;
                if stopped() {
                    return errors::server::read_cancelled().fail();
                }
                let mut matches = Vec::new();
                for matched in candidate.matches(pattern) {
                    let previous = count.fetch_add(1, Ordering::Relaxed);
                    bounds.check_matches(previous as u64 + 1)?;
                    matches.push(matched);
                }
                if !matches.is_empty() {
                    found.push((position, matches));
                }
            }
        })
        .collect::<Result<Vec<_>, RiftError>>()?;
    drop(several);
    let mut found = found.into_iter().flatten().collect::<Vec<_>>();
    found.sort_unstable_by_key(|(position, _)| *position);
    Ok(found)
}

/// The declaration one `pattern` symbol hit answers for: the file holding it, a project
/// path or a source unit, and its byte range there.
///
/// A pattern search answers one symbol hit per declaration holding a match, at its first
/// match, in a project and in a package alike. A symbol declared in several files, a type
/// and its `impl` blocks, answers once per declaration, and repeated matches of one
/// declaration collapse.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PatternDeclaration<'a> {
    file: DeclarationFile<'a>,
    start: u64,
    end: u64,
}

/// The file a declaration sits in: a project path, or the source unit of a package file.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum DeclarationFile<'a> {
    Path(&'a str),
    Unit(&'a str),
}

impl<'a> PatternDeclaration<'a> {
    /// The declaration spanning `start..end` in the project file at `path`.
    fn in_project(path: &'a ProjectPath, start: u64, end: u64) -> Self {
        Self {
            file: DeclarationFile::Path(path.as_str()),
            start,
            end,
        }
    }

    /// The declaration a symbol hit answers for, or `None` for another hit or a symbol hit
    /// that carries no file or no range.
    #[must_use]
    pub fn of(hit: &'a SearchHit) -> Option<Self> {
        let SearchHitTarget::Symbol { .. } = &hit.hit else {
            return None;
        };
        let range = hit.range.as_ref()?;
        let file = match (&hit.path, &hit.unit) {
            (Some(path), _) => DeclarationFile::Path(path.0.as_str()),
            (None, Some(unit)) => DeclarationFile::Unit(unit.as_str()),
            (None, None) => return None,
        };
        Some(Self {
            file,
            start: range.start,
            end: range.end,
        })
    }
}

/// One candidate's matches as they are recorded: the declarations already answered, and
/// the file's line starts once a file hit needs them.
struct FileMatches<'a> {
    candidate: &'a Candidate<'a>,
    declared: BTreeSet<PatternDeclaration<'a>>,
    starts: Option<Vec<usize>>,
}

impl<'a> FileMatches<'a> {
    fn new(candidate: &'a Candidate<'a>) -> Self {
        Self {
            candidate,
            declared: BTreeSet::new(),
            starts: None,
        }
    }

    /// The hit for the smallest declaration holding `start..end`, when the file is parsed
    /// and that declaration has not answered yet.
    fn declaration_hit(
        &mut self,
        start: u64,
        end: u64,
        payloads: HitPayloads,
    ) -> Result<Option<SearchHit>, RiftError> {
        let owner = self.candidate.owner;
        let Some(parsed) = owner.file(self.candidate.path()) else {
            return Ok(None);
        };
        let Some(symbol) = parsed.enclosing_symbol(start, end) else {
            return Ok(None);
        };
        let declaration = PatternDeclaration::in_project(
            self.candidate.path(),
            symbol.range.start,
            symbol.range.end,
        );
        if !self.declared.insert(declaration) {
            return Ok(None);
        }
        let matched = SymbolMatch {
            file: parsed,
            symbol,
            // A pattern hit carries no score, so the identifier rank no reader weighs is
            // the one class a text match reaches a declaration through.
            rank: IdentifierMatchClass::Substring.into(),
        };
        build_symbol_hit(owner, matched, None, vec![MatchedField::Content], payloads).map(Some)
    }

    /// The file hit for one match: its byte range, its line, and the line itself when
    /// the request asked for `source`.
    fn match_hit(&mut self, matched: Range<u64>, payloads: HitPayloads) -> SearchHit {
        let file = self.candidate.file;
        let text = file.content();
        let starts = self.starts.get_or_insert_with(|| line_starts(text));
        let line = line_of(starts, matched.start);
        let hit = match self.candidate.owner.file(file.path()) {
            Some(parsed) => SearchHitTarget::File {
                size: u64::try_from(text.len()).unwrap_or(u64::MAX),
                languages: vec![parsed.syntax().language().clone()],
            },
            None => text_file_hit_target(file),
        };
        SearchHit {
            hit,
            score: None,
            matched_by: vec![MatchedField::Content],
            source: payloads
                .source
                .then(|| matched_line(text, starts, line).to_owned()),
            range: Some(TextRange {
                start: matched.start,
                end: matched.end,
            }),
            line: Some(line),
            path: Some(project_path(file.path())),
            unit: None,
            traversal_path: None,
            distance: None,
            change: None,
            last_revision: None,
        }
    }
}

/// The text of 1-based `line`, without its ending.
fn matched_line<'t>(text: &'t str, starts: &[usize], line: u64) -> &'t str {
    let index = usize::try_from(line.saturating_sub(1)).unwrap_or(usize::MAX);
    let start = starts.get(index).copied().unwrap_or(text.len());
    let end = starts.get(index + 1).copied().unwrap_or(text.len());
    without_ending(&text[start..end])
}

impl ReadService {
    /// Answers the project side of a `pattern` search.
    ///
    /// The store's candidates name the files and rows to verify; a notebook and a file
    /// holding a line longer than one chunk join them whole, and so does every
    /// `paths.force_include` file. A pattern with no prefilter verifies every held file
    /// whole under the same bounds. The hits carry no
    /// score, so `relevance` keeps them in path order, then by offset, a declaration at
    /// its first match. A `global` scope verifies no project file: its matches come from
    /// the packages alone, which the caller adds.
    ///
    /// The caller waits for trigram readiness before selecting the store's rows. An answer
    /// that carries no selection verifies every held file whole too, and gives the same hits.
    ///
    /// The search ends with `read_cancelled` once `stopped` answers true, which it asks
    /// before each file.
    pub(super) fn search_pattern(
        &self,
        (params, rows): (&SearchParams, SearchRows),
        pattern: &Pattern,
        store: &StoreAnswer,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Result<SearchResult, RiftError> {
        self.accept_search_revision(params)?;
        let limit = rows.limit(params)?;
        let selected = self.selected_paths(params.paths.as_ref())?;
        let candidates = if params.scope == SearchScope::Global {
            Vec::new()
        } else {
            self.pattern_candidates(pattern, store.pattern_candidates(), &selected)?
        };
        let mut verification = Verification::new(params.target, HitPayloads::requested(params));
        if params.target == SearchParamsTarget::Symbol {
            // A declaration answers once. Read its matches without holding all their ranges.
            for candidate in &candidates {
                if stopped() {
                    return errors::server::read_cancelled().fail();
                }
                verification.verified(candidate, candidate.matches(pattern))?;
            }
        } else {
            for (position, found) in
                matches_in(&candidates, pattern, store.pattern_bounds(), stopped)?
            {
                if stopped() {
                    return errors::server::read_cancelled().fail();
                }
                verification.verified(&candidates[position], found.into_iter())?;
            }
        }
        let mut results = verification.results;
        let mut warnings = self.warnings();
        warnings.extend(selected.warnings());
        if params.order != ResultOrder::Relevance {
            order_hits(&mut results, params.order);
        }
        let (mut results, pagination) = page(results, params.page, limit);
        populate_symbol_lines(
            &mut results,
            self.index(),
            selected.force_include.as_ref(),
            &mut FileLines::default(),
        )?;
        Ok(SearchResult {
            view: None,
            revision: Some(self.served_revision()?),
            results,
            pagination,
            warnings,
        })
    }

    /// The store's selected rows in path order, screened by the request's `paths`, with
    /// every `paths.force_include` file whole. A pattern without a prefilter scans files.
    fn pattern_candidates<'a>(
        &'a self,
        pattern: &Pattern,
        selection: Option<&'a PatternCandidates>,
        selected: &'a SelectedPaths,
    ) -> Result<Vec<Candidate<'a>>, RiftError> {
        let index = self.index();
        let Some(selection) = selection.filter(|_| pattern.prefilter().is_some()) else {
            let every = index
                .searched_text_files()
                .map(|file| Candidate::whole(index, file));
            return Ok(self.screened(every, selected));
        };
        if let Some(unindexed) = selection.unindexed() {
            return errors::server::read_unavailable()
                .operation("pattern search")
                .detail(format!(
                    "indexing: {} of {} rows of file text are in the trigram index",
                    unindexed.prepared(),
                    unindexed.total(),
                ))
                .fail();
        }
        Ok(self.screened(self.selected_candidates(selection.candidates()), selected))
    }

    /// `chosen`, screened by the request's `paths`, with every `paths.force_include` file
    /// whole, in path order. A file named twice is verified as its later entry names it.
    fn screened<'a>(
        &'a self,
        chosen: impl Iterator<Item = Candidate<'a>>,
        selected: &'a SelectedPaths,
    ) -> Vec<Candidate<'a>> {
        let index = self.index();
        let mut files: BTreeMap<&'a ProjectPath, Candidate<'a>> = chosen
            .filter(|candidate| includes(selected.matcher.as_ref(), index.root(), candidate.path()))
            .map(|candidate| (candidate.path(), candidate))
            .collect();
        if let Some(extra) = selected.force_include.as_ref() {
            files.extend(
                extra
                    .text_files()
                    .map(|file| (file.path(), Candidate::whole(extra, file))),
            );
        }
        files.into_values().collect()
    }

    /// `rows` as the files to verify, and every file the trigram index cannot rule out,
    /// whole: its whole-file candidates follow the selected rows, so a file both name is
    /// verified whole.
    fn selected_candidates<'a>(
        &'a self,
        rows: &'a [PatternCandidate],
    ) -> impl Iterator<Item = Candidate<'a>> {
        let index = self.index();
        let rows = rows.iter().filter_map(move |chosen| {
            let file = index.text_file(chosen.path())?;
            let spans = chosen.spans().iter().map(text_span).collect();
            Some(Candidate {
                owner: index,
                file,
                spans: Some(spans),
            })
        });
        let whole = index
            .whole_file_candidates()
            .map(move |file| Candidate::whole(index, file));
        rows.chain(whole)
    }
}
