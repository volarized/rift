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
    text_file_hit_target,
};
use crate::engine_read::EngineReferences;
use crate::read::{ReadService, RiftError, excerpt, page, project_path};
use rift_syntax::ByteRange;

/// The `[search]` bounds one `pattern` search runs under.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PatternBounds {
    compiled_bytes_max: usize,
    matches_max: u64,
    source_bytes_left: usize,
}

impl PatternBounds {
    /// Most file matches one pattern search can return across the project and packages.
    pub const PATTERN_MATCHES_MAX: u64 = 200_000;

    #[cfg(test)]
    pub(super) const fn with_matches_max(mut self, maximum: u64) -> Self {
        self.matches_max = maximum;
        self
    }

    #[cfg(test)]
    pub(super) const fn with_source_bytes(mut self, bytes: usize) -> Self {
        self.source_bytes_left = bytes;
        self
    }

    /// Charges source text before retaining it in a pattern answer.
    ///
    /// # Errors
    ///
    /// Refuses a search whose selected hits would retain too much source.
    pub fn retain_source(&mut self, bytes: usize) -> Result<(), RiftError> {
        let Some(left) = self.source_bytes_left.checked_sub(bytes) else {
            return errors::server::read_invalid()
                .field("pattern")
                .violation("the matched source exceeds the size limit. Omit `source` or narrow the pattern")
                .fail();
        };
        self.source_bytes_left = left;
        Ok(())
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
                 Select fewer files or packages, or narrow the pattern",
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
            source_bytes_left: 16 * 1024 * 1024,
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

enum Verification {
    Whole,
    Rows(Vec<Range<usize>>),
    /// A declaration remains searchable when text search skips the file.
    Names,
}

/// One file and the portions of it the pattern may read.
struct Candidate<'a> {
    owner: &'a WorkspaceIndex,
    file: &'a TextSourceFile,
    verify: Verification,
}

impl<'a> Candidate<'a> {
    /// `file` of `owner`, verified whole.
    const fn whole(owner: &'a WorkspaceIndex, file: &'a TextSourceFile) -> Self {
        Self {
            owner,
            file,
            verify: Verification::Whole,
        }
    }

    /// The spans to verify: the selected rows when every one of them sits on character
    /// boundaries inside the held text, the whole text otherwise. A stored row that
    /// disagrees with the held text is verified whole rather than trusted.
    fn spans(&self) -> Vec<Range<usize>> {
        let text = self.file.content();
        let whole = || std::iter::once(0..text.len()).collect();
        let spans = match &self.verify {
            Verification::Whole => return whole(),
            Verification::Rows(spans) => spans,
            Verification::Names => {
                return self
                    .owner
                    .file(self.path())
                    .into_iter()
                    .flat_map(|parsed| parsed.syntax().symbols())
                    .filter_map(|symbol| symbol.name_range)
                    .map(|name| text_span(&(name.start..name.end)))
                    .filter(|span| text.get(span.clone()).is_some())
                    .collect();
            }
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

/// Verified ranges awaiting the combined project and package match count.
pub struct PatternMatches {
    selected: Box<SelectedPaths>,
    files: Vec<FileMatches>,
    bounds: PatternBounds,
    file_count: u64,
}

struct FileMatches {
    path: ProjectPath,
    ranges: Vec<Range<usize>>,
    names_only: bool,
}

impl PatternMatches {
    /// The project matches that count against the package search limit.
    #[must_use]
    pub const fn file_count(&self) -> u64 {
        self.file_count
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
    target: SearchParamsTarget,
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
                let mut declared = BTreeSet::new();
                for matched in candidate.matches(pattern) {
                    if (target == SearchParamsTarget::Symbol
                        || matches!(candidate.verify, Verification::Names))
                        && !candidate.first_declaration(&matched, &mut declared)
                    {
                        continue;
                    }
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
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PatternDeclaration {
    file: DeclarationFile,
    start: u64,
    end: u64,
}

/// The file a declaration sits in: a project path, or the source unit of a package file.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum DeclarationFile {
    Path(String),
    Unit(String),
}

impl PatternDeclaration {
    /// The declaration a symbol hit answers for, or `None` for another hit or a symbol hit
    /// that carries no file or no range.
    #[must_use]
    pub fn of(hit: &SearchHit) -> Option<Self> {
        let SearchHitTarget::Symbol { .. } = &hit.hit else {
            return None;
        };
        let range = hit.range.as_ref()?;
        let file = match (&hit.path, &hit.unit) {
            (Some(path), _) => DeclarationFile::Path(path.0.clone()),
            (None, Some(unit)) => DeclarationFile::Unit(unit.to_string()),
            (None, None) => return None,
        };
        Some(Self {
            file,
            start: range.start,
            end: range.end,
        })
    }
}

impl Candidate<'_> {
    /// A symbol search retains one range per declaration, even when a pattern
    /// matches every character of its body.
    fn first_declaration(
        &self,
        matched: &Range<usize>,
        declared: &mut BTreeSet<(u64, u64)>,
    ) -> bool {
        self.owner
            .file(self.path())
            .and_then(|parsed| parsed.enclosing_symbol(matched.start as u64, matched.end as u64))
            .is_some_and(|symbol| declared.insert((symbol.range.start, symbol.range.end)))
    }

    fn verified(
        &self,
        found: &[Range<usize>],
        target: SearchParamsTarget,
        results: &mut Vec<SearchHit>,
    ) -> Result<(), RiftError> {
        let mut declared = BTreeSet::new();
        for matched in found {
            let start = matched.start as u64;
            let end = matched.end as u64;
            if target != SearchParamsTarget::File
                && let Some(parsed) = self.owner.file(self.path())
                && let Some(symbol) = parsed.enclosing_symbol(start, end)
                && (target == SearchParamsTarget::Symbol
                    || declared.insert((symbol.range.start, symbol.range.end)))
            {
                let matched = SymbolMatch {
                    file: parsed,
                    symbol,
                    // A pattern hit carries no score, so the identifier rank no reader weighs is
                    // the one class a text match reaches a declaration through.
                    rank: IdentifierMatchClass::Substring.into(),
                };
                results.push(build_symbol_hit(
                    self.owner,
                    matched,
                    None,
                    vec![MatchedField::Content],
                    HitPayloads::default(),
                )?);
            }
            if target != SearchParamsTarget::Symbol {
                results.push(self.match_hit(start..end));
            }
        }
        Ok(())
    }

    /// Attaches line numbers and the requested source to this file's selected hits.
    fn populate(
        &self,
        hits: Vec<&mut SearchHit>,
        source: bool,
        bounds: &mut PatternBounds,
    ) -> Result<(), RiftError> {
        let mut file_lines = None;
        let mut symbol_lines = None;
        for hit in hits {
            let Some(range) = &hit.range else { continue };
            let decoded = self
                .owner
                .file(self.path())
                .and_then(|file| file.decoded_range(range));
            let range = decoded.as_ref().unwrap_or(range);
            let (line, text) = if matches!(hit.hit, SearchHitTarget::Symbol { .. })
                && let Some(parsed) = self.owner.file(self.path())
            {
                let starts = symbol_lines.get_or_insert_with(|| line_starts(parsed.source()));
                let range = ByteRange {
                    start: range.start,
                    end: range.end,
                };
                (line_of(starts, range.start), excerpt(parsed, range))
            } else {
                let text = self.file.content();
                let starts = file_lines.get_or_insert_with(|| line_starts(text));
                let line = line_of(starts, range.start);
                (line, matched_line(text, starts, line))
            };
            hit.line = Some(line);
            if source {
                bounds.retain_source(text.len())?;
                hit.source = Some(text.to_owned());
            }
        }
        Ok(())
    }

    fn match_hit(&self, matched: Range<u64>) -> SearchHit {
        let file = self.file;
        let hit = match self.owner.file(file.path()) {
            Some(parsed) => SearchHitTarget::File {
                size: parsed.original_len(),
                languages: vec![parsed.syntax().language().clone()],
            },
            None => text_file_hit_target(file),
        };
        SearchHit {
            hit,
            score: None,
            matched_by: vec![MatchedField::Content],
            source: None,
            range: Some({
                let range = TextRange {
                    start: matched.start,
                    end: matched.end,
                };
                match self.owner.file(file.path()) {
                    Some(parsed) => parsed.original_range(range),
                    None => range,
                }
            }),
            line: None,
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
    /// Verifies project files without building hits, so a package count can
    /// refuse the whole search before either side builds rows.
    ///
    /// # Errors
    ///
    /// Returns the validation, matching, or cancellation failure.
    pub fn prepare_pattern(
        &self,
        params: &SearchParams,
        store: &StoreAnswer,
        references: &EngineReferences,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Result<PatternMatches, RiftError> {
        self.validate_dependency_scope(
            &params.scope,
            crate::read::is_git_revision(params.revision.as_ref()),
        )?;
        let Some(pattern) = self.validated_pattern(params, store, references)? else {
            return errors::server::read_invalid()
                .field("pattern")
                .violation("missing pattern")
                .fail();
        };
        self.match_pattern(params, &pattern, store, stopped)
    }

    pub(super) fn match_pattern(
        &self,
        params: &SearchParams,
        pattern: &Pattern,
        store: &StoreAnswer,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Result<PatternMatches, RiftError> {
        self.accept_search_revision(params)?;
        let selected = self.selected_paths(params.paths.as_ref())?;
        let candidates = if params.scope == SearchScope::Global {
            Vec::new()
        } else {
            self.pattern_candidates(
                pattern,
                store.pattern_candidates(),
                &selected,
                params.target,
            )?
        };
        let bounds = store.pattern_bounds();
        let found = matches_in(&candidates, pattern, params.target, bounds, stopped)?;
        let file_count = found.iter().map(|(_, ranges)| ranges.len() as u64).sum();
        let files = found
            .into_iter()
            .map(|(position, ranges)| FileMatches {
                path: candidates[position].path().clone(),
                ranges,
                names_only: matches!(candidates[position].verify, Verification::Names),
            })
            .collect();
        Ok(PatternMatches {
            selected: Box::new(selected),
            files,
            bounds,
            file_count,
        })
    }

    fn pattern_candidate<'a>(
        &'a self,
        selected: &'a SelectedPaths,
        path: &ProjectPath,
    ) -> Result<Candidate<'a>, RiftError> {
        let (owner, file) = selected
            .force_include
            .as_ref()
            .and_then(|extra| extra.text_file(path).map(|file| (extra, file)))
            .or_else(|| {
                self.index()
                    .text_file(path)
                    .map(|file| (self.index(), file))
            })
            .ok_or_else(|| errors::server::read_not_found().path(path.as_str()).error())?;
        Ok(Candidate::whole(owner, file))
    }

    /// Build hits only after the combined count is accepted. A package read
    /// that needs another page of source uses these hits to find that page.
    ///
    /// # Errors
    ///
    /// Returns cancellation or a hit assembly failure.
    pub fn pattern_hits(
        &self,
        target: SearchParamsTarget,
        matches: &PatternMatches,
        stopped: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<SearchHit>, RiftError> {
        let mut results = Vec::new();
        for file in &matches.files {
            if stopped() {
                return errors::server::read_cancelled().fail();
            }
            self.pattern_candidate(&matches.selected, &file.path)?
                .verified(
                    &file.ranges,
                    if file.names_only {
                        SearchParamsTarget::Symbol
                    } else {
                        target
                    },
                    &mut results,
                )?;
        }
        Ok(results)
    }

    /// Builds the accepted hits on the same publication, then attaches lines and
    /// source only to the window selected by `select`, including a package merge.
    ///
    /// # Errors
    ///
    /// Returns a cancellation, a hit assembly failure or a source size refusal.
    pub fn finish_pattern(
        &self,
        (params, rows): (&SearchParams, SearchRows),
        matches: &PatternMatches,
        stopped: &(dyn Fn() -> bool + Sync),
        select: impl FnOnce(SearchResult) -> SearchResult,
    ) -> Result<SearchResult, RiftError> {
        let limit = rows.limit(params)?;
        let mut results = self.pattern_hits(params.target, matches, stopped)?;
        let mut bounds = matches.bounds;
        let selected = &matches.selected;
        let mut warnings = self.warnings();
        warnings.extend(selected.warnings());
        if params.order != ResultOrder::Relevance {
            order_hits(&mut results, params.order);
        }
        let (results, pagination) = page(results, params.page, limit);
        let mut answer = select(SearchResult {
            text_revisions: vec![Some(self.text_revision()?)],
            view: None,
            revision: Some(self.served_revision()?),
            results,
            pagination,
            warnings,
        });
        // A file can appear throughout an identity-ordered page. Group its hits
        // without changing their order so only one file's line starts are held.
        let mut by_path = BTreeMap::new();
        for hit in &mut answer.results {
            if let Some(path) = &hit.path {
                by_path
                    .entry(path.0.clone())
                    .or_insert_with(Vec::new)
                    .push(hit);
            } else if let Some(source) = &hit.source {
                bounds.retain_source(source.len())?;
            }
        }
        for (path, hits) in by_path {
            let path = ProjectPath::new(path).map_err(|error| {
                errors::server::read_invalid()
                    .field("path")
                    .violation(error.to_string())
                    .error()
            })?;
            self.pattern_candidate(selected, &path)?.populate(
                hits,
                params.include.source,
                &mut bounds,
            )?;
        }
        Ok(answer)
    }

    /// The store's selected rows in path order, screened by the request's `paths`, with
    /// every `paths.force_include` file whole. A pattern without a prefilter scans files.
    fn pattern_candidates<'a>(
        &'a self,
        pattern: &Pattern,
        selection: Option<&'a PatternCandidates>,
        selected: &'a SelectedPaths,
        target: SearchParamsTarget,
    ) -> Result<Vec<Candidate<'a>>, RiftError> {
        let index = self.index();
        let names = (selected.skipped > 0
            && matches!(target, SearchParamsTarget::Symbol | SearchParamsTarget::All))
        .then(|| index.skipped_text_files())
        .into_iter()
        .flatten()
        .map(|file| Candidate {
            owner: index,
            file,
            verify: Verification::Names,
        });
        let Some(selection) = selection.filter(|_| pattern.prefilter().is_some()) else {
            let every = index
                .searched_text_files()
                .map(|file| Candidate::whole(index, file));
            return Ok(self.screened(every.chain(names), selected));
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
        Ok(self.screened(
            self.selected_candidates(selection.candidates())
                .chain(names),
            selected,
        ))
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
                verify: Verification::Rows(spans),
            })
        });
        let whole = index
            .whole_file_candidates()
            .map(move |file| Candidate::whole(index, file));
        rows.chain(whole)
    }
}
