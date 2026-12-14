use std::error::Error;
use std::fmt::Write as _;
use std::fs;

use rift_core::{SourceVisibility, TextFileInclusion};
use rift_index::{LexicalIndexLimits, WorkspaceIndexLimits};
use rift_protocol::configuration::{
    ByteSize, HistoryConfiguration, LargeFileStrategy, SearchConfiguration,
};
use rift_protocol::read::{
    MatchedField, ReadWarning, SEARCH_PATTERN_CHARS_MAX, SearchHitTarget, SearchParams,
    SearchResult,
};
use rift_search::{RevisionScoped, SearchIndex};
use serde_json::{Value, json};
use tempfile::TempDir;

use super::{PatternBounds, PatternDeclaration, StoreAnswer, accepted_pattern};
use crate::read::ReadService;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// Chunk bound small enough that `notes/long.txt` is stored as several rows.
const CHUNK_BYTES: u64 = 1_024;

/// A tree holding a parsed Rust file, a CRLF file, a multibyte file, and a text file past
/// the chunk bound whose one `NEEDLE` sits in a later chunk.
fn fixture() -> TestResult<(TempDir, ReadService)> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join("notes"))?;
    fs::write(
        root.join("src/lib.rs"),
        "pub fn alpha() {\n    todo!()\n}\n// TODO: beta;\n",
    )?;
    fs::write(root.join("notes/crlf.txt"), "let a = 1;\r\nFIXME = 2;\r\n")?;
    fs::write(
        root.join("notes/grusse.txt"),
        "gr\u{fc}\u{df}e \u{65e5}\u{672c}\u{8a9e} TODO\nzeile 123\n",
    )?;
    let mut long = String::new();
    for line in 0..200 {
        writeln!(long, "filler line {line:03} of text")?;
    }
    long.push_str("the NEEDLE sits here\n");
    fs::write(root.join("notes/long.txt"), long)?;
    let service = service_over(root)?;
    Ok((directory, service))
}

fn service_over(root: &std::path::Path) -> TestResult<ReadService> {
    let include = TextFileInclusion::default().include().to_vec();
    Ok(ReadService::build(
        root,
        WorkspaceIndexLimits::default(),
        &SourceVisibility::default(),
        &TextFileInclusion::new(include, CHUNK_BYTES),
        HistoryConfiguration::default(),
    )?)
}

/// Trigram batches one fixture store takes at most before its index holds every row.
const TRIGRAM_BATCHES_MAX: usize = 64;

/// A store holding `service`'s tree, its trigram index behind the rows the write stored.
async fn written_store(directory: &TempDir, service: &ReadService) -> TestResult<SearchIndex> {
    let limits = LexicalIndexLimits::default();
    let state = directory.path().join(".rift-test-db");
    std::fs::create_dir_all(&state)?;
    let store = SearchIndex::open(&state, limits).await?;
    store
        .replace_lexical(&service.index_documents(), service.tree_revision())
        .await?;
    Ok(store)
}

/// Runs trigram batches until `store`'s trigram index holds every row the store does.
async fn catch_up_trigrams(store: &SearchIndex) -> TestResult {
    for _batch in 0..TRIGRAM_BATCHES_MAX {
        if store.index_trigrams().await?.pending() == 0 {
            return Ok(());
        }
    }
    Err("the trigram index never caught up with the fixture store".into())
}

/// A store holding `service`'s tree with its trigram index caught up.
async fn published_store(directory: &TempDir, service: &ReadService) -> TestResult<SearchIndex> {
    let store = written_store(directory, service).await?;
    catch_up_trigrams(&store).await?;
    Ok(store)
}

fn params(request: Value) -> TestResult<SearchParams> {
    Ok(serde_json::from_value(request)?)
}

/// What the store selects for `request`'s pattern under `bounds`, as the answer the read
/// path takes.
async fn store_answer(
    store: &SearchIndex,
    service: &ReadService,
    request: &SearchParams,
    bounds: PatternBounds,
) -> TestResult<StoreAnswer> {
    let answer = StoreAnswer::identifier_only().with_pattern_bounds(bounds);
    let pattern = accepted_pattern(request, bounds)?.ok_or("the request names a pattern")?;
    let Some(prefilter) = pattern.prefilter() else {
        return Ok(answer);
    };
    let scoped = store
        .pattern_candidates(
            service.tree_revision(),
            prefilter,
            pattern.is_line_bound(),
            bounds.candidate_rows_max(),
        )
        .await?;
    let RevisionScoped::Matched(candidates) = scoped else {
        return Err("the store holds the revision it was just stamped with".into());
    };
    Ok(answer.with_pattern_candidates(candidates))
}

/// Each hit as path, line, range start, and range end.
fn located(result: &SearchResult) -> Vec<(String, u64, u64, u64)> {
    result
        .results
        .iter()
        .map(|hit| {
            let range = hit.range.as_ref().expect("a pattern hit carries its range");
            (
                hit.path.as_ref().expect("a hit carries its path").0.clone(),
                hit.line.expect("a pattern hit carries its line"),
                range.start,
                range.end,
            )
        })
        .collect()
}

/// Searches `request` through the trigram candidates, and checks the answer equals the
/// one a scan of every held file gives: the candidates lose no match.
async fn searched(
    directory: &TempDir,
    service: &ReadService,
    request: Value,
) -> TestResult<SearchResult> {
    let request = params(request)?;
    let store = published_store(directory, service).await?;
    let answer = store_answer(&store, service, &request, PatternBounds::default()).await?;
    let result = service.search(&request, &answer)?;
    let scanned = service.search(&request, &StoreAnswer::identifier_only())?;
    assert_eq!(
        located(&result),
        located(&scanned),
        "candidates dropped a match"
    );
    Ok(result)
}

#[tokio::test]
async fn an_alternation_answers_file_hits_with_line_and_range() -> TestResult {
    let (directory, service) = fixture()?;
    let result = searched(
        &directory,
        &service,
        json!({"pattern": "TODO|FIXME", "target": "file"}),
    )
    .await?;
    assert_eq!(
        located(&result),
        [
            ("notes/crlf.txt".to_owned(), 2, 12, 17),
            ("notes/grusse.txt".to_owned(), 1, 18, 22),
            ("src/lib.rs".to_owned(), 4, 34, 38),
        ]
    );
    let first = &result.results[0];
    assert_eq!(first.matched_by, [MatchedField::Content]);
    assert_eq!(first.score, None);
    assert_eq!(first.source, None, "no source was asked for");
    assert!(result.warnings.is_empty(), "{:?}", result.warnings);
    Ok(())
}

#[tokio::test]
async fn case_insensitive_matching_is_the_inline_flag() -> TestResult {
    let (directory, service) = fixture()?;
    let result = searched(
        &directory,
        &service,
        json!({"pattern": "(?i)todo", "target": "file"}),
    )
    .await?;
    let lines: Vec<_> = located(&result)
        .into_iter()
        .map(|(path, line, ..)| (path, line))
        .collect();
    assert_eq!(
        lines,
        [
            ("notes/grusse.txt".to_owned(), 1),
            ("src/lib.rs".to_owned(), 2),
            ("src/lib.rs".to_owned(), 4),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn a_crlf_line_ends_after_its_carriage_return_as_ripgrep_reads_it() -> TestResult {
    let (directory, service) = fixture()?;
    let semicolon_at_end = searched(&directory, &service, json!({"pattern": "2;$"})).await?;
    assert!(
        semicolon_at_end.results.is_empty(),
        "`$` sits before `\\n` alone"
    );
    let carriage = searched(&directory, &service, json!({"pattern": "2;\\r$"})).await?;
    assert_eq!(
        located(&carriage),
        [("notes/crlf.txt".to_owned(), 2, 20, 23)]
    );
    Ok(())
}

#[tokio::test]
async fn a_multibyte_line_answers_byte_offsets_and_its_line_as_source() -> TestResult {
    let (directory, service) = fixture()?;
    let result = searched(
        &directory,
        &service,
        json!({"pattern": "\u{65e5}\u{672c}\u{8a9e}", "include": {"source": true}}),
    )
    .await?;
    assert_eq!(
        located(&result),
        [("notes/grusse.txt".to_owned(), 1, 8, 17)]
    );
    assert_eq!(
        result.results[0].source.as_deref(),
        Some("gr\u{fc}\u{df}e \u{65e5}\u{672c}\u{8a9e} TODO")
    );
    Ok(())
}

#[tokio::test]
async fn a_pattern_with_no_prefilter_scans_every_held_file() -> TestResult {
    let (_directory, service) = fixture()?;
    let request =
        params(json!({"pattern": "[0-9]{3}", "paths": {"include": ["notes/grusse.txt"]}}))?;
    let pattern = accepted_pattern(&request, PatternBounds::default())?.ok_or("names a pattern")?;
    assert!(pattern.prefilter().is_none());
    let result = service.search(&request, &StoreAnswer::identifier_only())?;
    assert_eq!(
        located(&result),
        [("notes/grusse.txt".to_owned(), 2, 29, 32)]
    );
    Ok(())
}

#[tokio::test]
async fn a_match_in_a_later_chunk_answers_its_offset_in_the_file() -> TestResult {
    let (directory, service) = fixture()?;
    let text = fs::read_to_string(directory.path().join("notes/long.txt"))?;
    assert!(
        text.len() as u64 > 3 * CHUNK_BYTES,
        "the file spans several chunks"
    );
    let start = text.find("NEEDLE").ok_or("the fixture holds the needle")? as u64;
    let store = published_store(&directory, &service).await?;
    let request = params(json!({"pattern": "NEEDLE"}))?;
    let answer = store_answer(&store, &service, &request, PatternBounds::default()).await?;
    let selected = answer
        .pattern_candidates()
        .ok_or("the store answered")?
        .candidates();
    assert_eq!(selected.len(), 1, "one file holds the needle");
    let [span] = selected[0].spans() else {
        return Err("one chunk row holds the needle".into());
    };
    assert!(span.start > 0 && span.start <= start && start < span.end);
    let result = service.search(&request, &answer)?;
    assert_eq!(
        located(&result),
        [("notes/long.txt".to_owned(), 201, start, start + 6)]
    );
    Ok(())
}

#[tokio::test]
async fn a_literal_line_feed_selects_whole_files_and_crosses_a_chunk() -> TestResult {
    let (directory, service) = fixture()?;
    let result = searched(
        &directory,
        &service,
        json!({"pattern": "041 of text\\nfiller line 042"}),
    )
    .await?;
    assert_eq!(located(&result).len(), 1);
    Ok(())
}

/// Each hit as its kind (a declaration's name, or `file`), path, and line.
fn kinds(result: &SearchResult) -> Vec<(String, String, u64)> {
    result
        .results
        .iter()
        .map(|hit| {
            let kind = match &hit.hit {
                SearchHitTarget::Symbol { symbol } => symbol.name.clone(),
                _ => "file".to_owned(),
            };
            let path = hit.path.as_ref().expect("a hit carries its path").0.clone();
            (kind, path, hit.line.expect("a hit carries its line"))
        })
        .collect()
}

#[tokio::test]
async fn target_symbol_answers_each_declaration_holding_a_match_once() -> TestResult {
    let (directory, service) = fixture()?;
    let symbols = searched(
        &directory,
        &service,
        json!({"pattern": "(?i)todo|alpha", "target": "symbol"}),
    )
    .await?;
    // `alpha` holds two matches; the `// TODO` comment sits outside every declaration.
    assert_eq!(
        kinds(&symbols),
        [("alpha".to_owned(), "src/lib.rs".to_owned(), 1)]
    );
    assert_eq!(symbols.results[0].matched_by, [MatchedField::Content]);
    assert_eq!(symbols.results[0].score, None);
    let both = searched(&directory, &service, json!({"pattern": "(?i)todo"})).await?;
    assert_eq!(
        kinds(&both),
        [
            ("file".to_owned(), "notes/grusse.txt".to_owned(), 1),
            ("alpha".to_owned(), "src/lib.rs".to_owned(), 1),
            ("file".to_owned(), "src/lib.rs".to_owned(), 2),
            ("file".to_owned(), "src/lib.rs".to_owned(), 4),
        ],
        "path order, then offset, a declaration at its first match"
    );
    let with_source = searched(
        &directory,
        &service,
        json!({"pattern": "todo!", "target": "symbol", "include": {"source": true}}),
    )
    .await?;
    assert_eq!(
        with_source.results[0].source.as_deref(),
        Some("pub fn alpha() {\n    todo!()\n}")
    );
    Ok(())
}

/// A symbol declared in several files answers once per declaration holding a match: the
/// type in `src/task.rs` and its `impl` block in `src/facade.rs` answer apart, in path
/// order, as a package answers them. A symbol with one declaration answers once, however
/// many of its matches the pattern finds.
#[tokio::test]
async fn a_symbol_declared_in_two_files_answers_once_per_declaration() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::create_dir_all(root.join("src"))?;
    fs::write(root.join("src/lib.rs"), "mod facade;\nmod task;\n")?;
    fs::write(
        root.join("src/task.rs"),
        "pub struct Task;\npub fn lone() { let _ = (\"Task\", \"Task\"); }\n",
    )?;
    fs::write(
        root.join("src/facade.rs"),
        "use crate::task::Task;\nimpl Task { pub fn start() {} }\n",
    )?;
    let service = service_over(root)?;
    let symbols = searched(
        &directory,
        &service,
        json!({"pattern": "Task", "target": "symbol"}),
    )
    .await?;
    assert_eq!(
        kinds(&symbols),
        [
            ("Task".to_owned(), "src/facade.rs".to_owned(), 2),
            ("Task".to_owned(), "src/task.rs".to_owned(), 1),
            ("lone".to_owned(), "src/task.rs".to_owned(), 2),
        ],
        "{symbols:#?}"
    );
    // The key a package answer reads off each hit is the one the project recorded.
    let keys: std::collections::BTreeSet<_> = symbols
        .results
        .iter()
        .map(|hit| PatternDeclaration::of(hit).ok_or("a symbol hit names its declaration"))
        .collect::<Result<_, _>>()?;
    assert_eq!(keys.len(), symbols.results.len());
    Ok(())
}

#[tokio::test]
async fn orders_other_than_relevance_sort_the_hits() -> TestResult {
    let (_directory, service) = fixture()?;
    let request = params(json!({"pattern": "(?i)todo", "order": "path", "max_results": 2}))?;
    let first = service.search(&request, &StoreAnswer::identifier_only())?;
    assert_eq!(first.pagination.pages, 2);
    assert_eq!(first.results.len(), 2);
    let request = params(json!({"pattern": "(?i)todo", "order": "identity"}))?;
    let identity = service.search(&request, &StoreAnswer::identifier_only())?;
    assert_eq!(identity.results.len(), 4);
    Ok(())
}

/// The refusal `request` meets, as its field and message.
fn refusal(
    service: &ReadService,
    request: Value,
    expected_slug: rift_error::ErrorSlug,
) -> TestResult<String> {
    let error = service
        .search(&params(request)?, &StoreAnswer::identifier_only())
        .expect_err("the request is refused");
    assert_eq!(error.slug(), expected_slug);
    assert!(
        error
            .context()
            .any(|(key, value)| key == "field" && value == "pattern"),
        "{error}"
    );
    Ok(error.to_string())
}

#[test]
fn refusals_name_the_field_and_the_bound() -> TestResult {
    let (_directory, service) = fixture()?;
    let too_long = "a".repeat(SEARCH_PATTERN_CHARS_MAX + 1);
    let cases = [
        (
            json!({"pattern": "useState("}),
            "unclosed group",
            rift_error::errors::ranking::pattern_syntax::SLUG,
        ),
        (
            json!({"pattern": too_long}),
            "exceeds the maximum 1024",
            rift_error::errors::server::read_invalid::SLUG,
        ),
        (
            json!({"pattern": ""}),
            "empty",
            rift_error::errors::server::read_invalid::SLUG,
        ),
        (
            json!({"pattern": "\\w{500}"}),
            "the compiled pattern exceeds 1048576 bytes",
            rift_error::errors::ranking::pattern_size::SLUG,
        ),
        (
            json!({"pattern": "TODO", "query": "todo"}),
            "`query`",
            rift_error::errors::server::read_invalid::SLUG,
        ),
        (
            json!({"pattern": "TODO", "traversal": {"seed": crate::read::tests::local_identity("rust", &["beacon", "alpha"])}}),
            "a walk answers edges",
            rift_error::errors::server::read_invalid::SLUG,
        ),
        (
            json!({"pattern": "TODO", "change": {"from": {"revision": "main"}}}),
            "committed revisions",
            rift_error::errors::server::read_invalid::SLUG,
        ),
        (
            json!({"pattern": "TODO", "revision": "rift://revision/git/main"}),
            "current tree alone",
            rift_error::errors::server::read_invalid::SLUG,
        ),
    ];
    for (request, expected, expected_slug) in cases {
        let message = refusal(&service, request.clone(), expected_slug)?;
        assert!(message.contains(expected), "{request}: {message}");
    }
    let documentation = service
        .search(
            &params(json!({"pattern": "TODO", "target": "documentation"}))?,
            &StoreAnswer::identifier_only(),
        )
        .expect_err("documentation blocks answer no pattern");
    assert_eq!(
        documentation.slug(),
        rift_error::errors::server::read_unsupported::SLUG
    );
    Ok(())
}

/// The schema's `maxLength` counts characters, so a pattern of the bound's count of
/// two-byte characters is accepted although it holds twice as many bytes, and one more
/// character refuses naming the count.
#[test]
fn the_pattern_bound_counts_characters_as_the_schema_does() -> TestResult {
    let at_bound = "\u{e9}".repeat(SEARCH_PATTERN_CHARS_MAX);
    assert_eq!(at_bound.len(), 2 * SEARCH_PATTERN_CHARS_MAX);
    let request = params(json!({ "pattern": at_bound }))?;
    assert!(accepted_pattern(&request, PatternBounds::default())?.is_some());
    let past_bound = params(json!({ "pattern": "\u{e9}".repeat(SEARCH_PATTERN_CHARS_MAX + 1) }))?;
    let error = accepted_pattern(&past_bound, PatternBounds::default())
        .expect_err("one character past the bound refuses");
    assert!(
        error
            .to_string()
            .contains("1025 characters exceeds the maximum 1024"),
        "{error}"
    );
    Ok(())
}

/// A `pattern` reaches packages beside `scope`, which the caller adds: `all` answers the
/// project's matches as `local` does, and `global` verifies no project file.
#[test]
fn a_package_scope_answers_the_project_side_of_a_pattern() -> TestResult {
    let (_directory, service) = fixture()?;
    let search = |scope: &str| -> TestResult<SearchResult> {
        let request = params(json!({"pattern": "TODO", "target": "all", "scope": scope}))?;
        Ok(service.search(&request, &StoreAnswer::identifier_only())?)
    };
    let local = search("local")?;
    assert!(!local.results.is_empty(), "{local:#?}");
    assert_eq!(search("all")?.results, local.results);
    let global = search("global")?;
    assert!(global.results.is_empty(), "{global:#?}");
    assert_eq!(global.pagination.pages, 0);
    Ok(())
}

/// `packages` travels to the global API beside a package-scoped `pattern`, so the project
/// side of `all` and `global` answers as it does without the argument. The `local` scope
/// refuses naming `packages`. A scope reaching packages beside a revision refuses naming
/// `scope`, which every search checks before `pattern`.
#[test]
fn packages_beside_a_pattern_refuse_only_where_the_argument_cannot_answer() -> TestResult {
    let (_directory, service) = fixture()?;
    let packages = json!([{"manager": "cargo", "name": "serde"}]);
    let refused = [
        (
            json!({"pattern": "TODO", "packages": packages}),
            "packages",
            "the local scope reads the project alone",
        ),
        (
            json!({"pattern": "TODO", "scope": "all", "revision": "rift://revision/git/main", "packages": packages}),
            "scope",
            "current tree alone",
        ),
    ];
    for (request, field, expected) in refused {
        let error = service
            .search(&params(request.clone())?, &StoreAnswer::identifier_only())
            .expect_err("the argument has nothing to change");
        assert_eq!(error.slug(), rift_error::errors::server::read_invalid::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "field" && value == field),
            "{request}: {error}"
        );
        let message = error.to_string();
        assert!(message.contains(expected), "{request}: {message}");
    }
    let search = |scope: &str| -> TestResult<SearchResult> {
        let request = params(
            json!({"pattern": "TODO", "target": "all", "scope": scope, "packages": packages}),
        )?;
        Ok(service.search(&request, &StoreAnswer::identifier_only())?)
    };
    let local = service.search(
        &params(json!({"pattern": "TODO", "target": "all"}))?,
        &StoreAnswer::identifier_only(),
    )?;
    assert!(!local.results.is_empty(), "{local:#?}");
    assert_eq!(search("all")?.results, local.results);
    assert!(search("global")?.results.is_empty());
    Ok(())
}

/// The bounds the default `[search]` table sets, with the one key `adjust` changes.
fn bounds_with(adjust: impl FnOnce(&mut SearchConfiguration)) -> PatternBounds {
    let mut search = SearchConfiguration::default();
    adjust(&mut search);
    PatternBounds::from(&search)
}

#[tokio::test]
async fn a_selection_past_the_candidate_rows_refuses_naming_the_bound() -> TestResult {
    let (directory, service) = fixture()?;
    let store = published_store(&directory, &service).await?;
    let request = params(json!({"pattern": "filler line"}))?;
    let bounds = bounds_with(|search| search.pattern_candidate_rows = 2);
    let answer = store_answer(&store, &service, &request, bounds).await?;
    assert_eq!(
        answer
            .pattern_candidates()
            .and_then(rift_index::PatternCandidates::truncated_at),
        Some(2),
        "every chunk of the long file holds the pattern"
    );
    let error = service
        .search(&request, &answer)
        .expect_err("a cut selection refuses");
    let message = error.to_string();
    assert!(
        message.contains("more than 2 candidate rows, the [search] pattern_candidate_rows bound"),
        "{message}"
    );
    Ok(())
}

/// The one `pattern_index_preparing` warning an answer carries, as its two counts.
fn preparing(result: &SearchResult) -> Option<(u64, u64)> {
    let mut found = result.warnings.iter().filter_map(|warning| match warning {
        ReadWarning::PatternIndexPreparing {
            prepared, total, ..
        } => Some((*prepared, *total)),
        _ => None,
    });
    let first = found.next();
    assert!(found.next().is_none(), "one warning at most: {result:?}");
    first
}

/// Before the trigram index takes the rows a write stored, a search verifies them beside
/// the rows the index selects while both fit the `[search]` bounds, and answers exactly
/// what a scan of every held file answers. Past `pattern_candidate_rows` or
/// `pattern_verified_size`, it answers from the rows the index holds and warns
/// `pattern_index_preparing`, counting them; once the index catches up, the answer is the
/// scan's again and carries no warning.
#[tokio::test]
async fn rows_the_trigram_index_lacks_are_verified_within_the_bounds_and_warned_past_them()
-> TestResult {
    let (directory, service) = fixture()?;
    let store = written_store(&directory, &service).await?;
    let request = params(json!({"pattern": "NEEDLE|TODO", "target": "file"}))?;
    let scanned = service.search(&request, &StoreAnswer::identifier_only())?;
    assert!(!scanned.results.is_empty(), "the fixture holds matches");

    let complete = store_answer(&store, &service, &request, PatternBounds::default()).await?;
    let unindexed = complete
        .pattern_candidates()
        .and_then(rift_index::PatternCandidates::unindexed)
        .ok_or("the write left every file row for the trigram index")?;
    assert_eq!(unindexed.prepared(), 0);
    let total = unindexed.total();
    assert!(total > 4, "the long file splits into several rows: {total}");
    let result = service.search(&request, &complete)?;
    assert_eq!(located(&result), located(&scanned));
    assert_eq!(preparing(&result), None, "the lacking rows were verified");

    for bounds in [
        bounds_with(|search| search.pattern_candidate_rows = 1),
        bounds_with(|search| search.pattern_verified_size = ByteSize::from_bytes(64)),
    ] {
        let answer = store_answer(&store, &service, &request, bounds).await?;
        let result = service.search(&request, &answer)?;
        assert_eq!(preparing(&result), Some((0, total)), "{bounds:?}");
        assert!(
            result.results.is_empty(),
            "the index holds no row, so nothing is verified: {result:?}"
        );
    }

    catch_up_trigrams(&store).await?;
    let caught_up = store_answer(&store, &service, &request, PatternBounds::default()).await?;
    assert_eq!(
        caught_up
            .pattern_candidates()
            .and_then(rift_index::PatternCandidates::unindexed),
        None
    );
    let result = service.search(&request, &caught_up)?;
    assert_eq!(located(&result), located(&scanned));
    assert_eq!(preparing(&result), None);
    Ok(())
}

#[test]
fn a_scan_past_the_verified_bytes_refuses_naming_the_bound() -> TestResult {
    let (_directory, service) = fixture()?;
    let bounds = bounds_with(|search| {
        search.pattern_verified_size = ByteSize::from_bytes(1 << 20);
    });
    let within = service.search(
        &params(json!({"pattern": "[0-9]{3}"}))?,
        &StoreAnswer::identifier_only().with_pattern_bounds(bounds),
    )?;
    assert!(!within.results.is_empty(), "the fixture fits the bound");

    let directory = tempfile::tempdir()?;
    let line = format!("{}\n", "x".repeat(1_000));
    fs::write(directory.path().join("big.txt"), line.repeat(1_100))?;
    let service = service_over(directory.path())?;
    let request = params(json!({"pattern": "y{3}"}))?;
    let error = service
        .search(
            &request,
            &StoreAnswer::identifier_only().with_pattern_bounds(bounds),
        )
        .expect_err("a scan past the bound refuses");
    assert!(
        error
            .to_string()
            .contains("more than 1048576 bytes to verify, the [search] pattern_verified_size"),
        "{error}"
    );
    Ok(())
}

#[test]
fn a_file_past_the_matches_bound_is_cut_and_warned_apart_from_the_result_bound() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("many.txt"), "x;\n".repeat(30))?;
    fs::write(directory.path().join("once.txt"), "x;\n")?;
    let service = service_over(directory.path())?;
    let bounds = bounds_with(|search| search.pattern_matches_per_file = 20);
    let request = params(json!({"pattern": "x;", "max_results": 10}))?;
    let result = service.search(
        &request,
        &StoreAnswer::identifier_only().with_pattern_bounds(bounds),
    )?;
    assert_eq!(result.pagination.pages, 3, "20 cut matches and one whole");
    assert_eq!(
        result.warnings,
        [ReadWarning::PatternMatchesTruncated {
            matches_per_file: 20,
            files: vec![
                rift_protocol::read::SourceAddress::parse(
                    "rift://source?namespace=local&path=many.txt"
                )
                .expect("source address")
            ],
        }],
        "the cut is its own warning, never results_truncated"
    );
    Ok(())
}

/// Once the hits reach the index's result bound no further file is verified, and the
/// answer cut at the bound warns `results_truncated`.
#[test]
fn verification_stops_at_the_result_bound_and_warns() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("a.txt"), "x;\nx;\nx;\n")?;
    fs::write(directory.path().join("b.txt"), "x;\n")?;
    let include = TextFileInclusion::default().include().to_vec();
    let service = ReadService::build(
        directory.path(),
        WorkspaceIndexLimits::new(10, 4_096, 8_192, 8, 2)?,
        &SourceVisibility::default(),
        &TextFileInclusion::new(include, CHUNK_BYTES),
        HistoryConfiguration::default(),
    )?;
    let request = params(json!({"pattern": "x;", "max_results": 10}))?;
    let result = service.search(&request, &StoreAnswer::identifier_only())?;
    let paths: Vec<String> = located(&result)
        .into_iter()
        .map(|(path, ..)| path)
        .collect();
    assert_eq!(paths, ["a.txt", "a.txt"]);
    assert_eq!(
        result.warnings,
        [ReadWarning::ResultsTruncated { results_max: 2 }]
    );
    Ok(())
}

#[tokio::test]
async fn notebooks_split_lines_and_force_included_files_are_verified_whole() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(
        root.join("notes.ipynb"),
        r#"{"cells":[{"cell_type":"code","source":["print('beacon')"],"metadata":{},"outputs":[],"execution_count":null}],"metadata":{},"nbformat":4,"nbformat_minor":5}"#,
    )?;
    let long_line = format!("{}beacon{}\n", "a".repeat(700), "b".repeat(700));
    fs::write(root.join("split.txt"), format!("head\n{long_line}tail\n"))?;
    fs::create_dir_all(root.join("vendor"))?;
    fs::write(root.join("vendor/hidden.txt"), "beacon in a hidden file\n")?;
    fs::write(root.join(".gitignore"), "vendor/\n")?;
    let service = service_over(root)?;
    let store = published_store(&directory, &service).await?;
    let request = params(json!({
        "pattern": "beacon",
        "target": "file",
        "paths": {"force_include": ["vendor/**"]},
    }))?;
    let answer = store_answer(&store, &service, &request, PatternBounds::default()).await?;
    let selected: Vec<&str> = answer
        .pattern_candidates()
        .ok_or("the store answered")?
        .candidates()
        .iter()
        .map(|candidate| candidate.path().as_str())
        .collect();
    assert!(
        !selected.contains(&"notes.ipynb"),
        "a cell row selects no file: {selected:?}"
    );
    let result = service.search(&request, &answer)?;
    let paths: Vec<String> = located(&result)
        .into_iter()
        .map(|(path, ..)| path)
        .collect();
    assert_eq!(paths, ["notes.ipynb", "split.txt", "vendor/hidden.txt"]);
    Ok(())
}

/// `\A` matches once, at the start of a file's text, so a `target: "file"` search lists
/// each file the `paths` select once, a parsed file and a chunked one alike.
#[tokio::test]
async fn a_start_of_text_pattern_lists_each_selected_file_once() -> TestResult {
    let (directory, service) = fixture()?;
    let listing = |include: &[&str]| json!({"pattern": r"\A", "paths": {"include": include}, "target": "file"});
    let notes = searched(&directory, &service, listing(&["notes/**"])).await?;
    let start = |path: &str| (path.to_owned(), 1, 0, 0);
    assert_eq!(
        located(&notes),
        [
            start("notes/crlf.txt"),
            start("notes/grusse.txt"),
            start("notes/long.txt")
        ]
    );
    let rust = searched(&directory, &service, listing(&["*.rs"])).await?;
    assert_eq!(located(&rust), [start("src/lib.rs")]);
    Ok(())
}

#[tokio::test]
async fn paths_narrow_the_verified_files() -> TestResult {
    let (directory, service) = fixture()?;
    let result = searched(
        &directory,
        &service,
        json!({"pattern": "TODO", "paths": {"include": ["src/**"]}}),
    )
    .await?;
    let paths: Vec<String> = located(&result)
        .into_iter()
        .map(|(path, ..)| path)
        .collect();
    assert_eq!(paths, ["src/lib.rs"]);
    Ok(())
}

/// A service over `root` whose syntax provider parses at most 2kb of one source, under
/// `strategy`.
fn service_under(root: &std::path::Path, strategy: LargeFileStrategy) -> TestResult<ReadService> {
    let limits = WorkspaceIndexLimits::default()
        .with_syntax(rift_syntax::SyntaxLimits::new(2_048, 250_000, 512)?)
        .with_large_files(strategy);
    let include = TextFileInclusion::default().include().to_vec();
    Ok(ReadService::build(
        root,
        limits,
        &SourceVisibility::default(),
        &TextFileInclusion::new(include, CHUNK_BYTES).with_large_files(strategy),
        HistoryConfiguration::default(),
    )?)
}

/// Writes a parsed file, a parsed file past the chunk bound, and one past the parse bound.
fn large_tree() -> TestResult<TempDir> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::write(root.join("lib.rs"), "pub fn beacon() {}\n")?;
    fs::write(
        root.join("wide.rs"),
        format!(
            "pub fn wide() {{}}\n{}// harbor wide\n",
            "// filler line\n".repeat(80)
        ),
    )?;
    fs::write(
        root.join("huge.rs"),
        format!(
            "pub const HUGE: &str = \"{}\";\n// harbor huge\n",
            "h".repeat(3_000)
        ),
    )?;
    Ok(directory)
}

/// Under `split`, a file past the parse bound answers a pattern from its held text. A bound
/// left its declarations out, so no answer names it (D37); a request that names the file
/// itself still gets the `large_file_unparsed` warning that says why it holds no declaration.
#[test]
fn split_verifies_unparsed_text_and_names_it_only_where_selected() -> TestResult {
    let directory = large_tree()?;
    let service = service_under(directory.path(), LargeFileStrategy::Split)?;
    let result = service.search(
        &params(json!({"pattern": "harbor \\w+", "target": "file"}))?,
        &StoreAnswer::identifier_only(),
    )?;
    let paths: Vec<String> = located(&result)
        .into_iter()
        .map(|(path, ..)| path)
        .collect();
    assert_eq!(paths, ["huge.rs", "wide.rs"]);
    let omitted = |warning: &ReadWarning| {
        matches!(
            warning,
            ReadWarning::LargeFileUnparsed { .. } | ReadWarning::SourceUnavailable { .. }
        )
    };
    assert!(
        !result.warnings.iter().any(omitted),
        "{:?}",
        result.warnings
    );
    let symbol = service.lookup_symbol(&serde_json::from_value(json!({"name": "HUGE"}))?)?;
    assert!(
        symbol.hits.is_empty(),
        "no declaration of huge.rs was extracted"
    );
    assert!(
        !symbol.warnings.iter().any(omitted),
        "{:?}",
        symbol.warnings
    );
    let selected = crate::read::source_warnings(service.index().warnings());
    let [ReadWarning::LargeFileUnparsed { files, detail }] = selected.as_slice() else {
        return Err(format!("one warning names the unparsed file: {selected:?}").into());
    };
    assert_eq!(
        files,
        &[
            rift_protocol::read::SourceAddress::parse("rift://source?namespace=local&path=huge.rs")
                .expect("source address")
        ]
    );
    assert!(detail.contains("max_file"), "{detail}");
    Ok(())
}

/// Under `skip`, the parsed file past the chunk bound and the file past the parse bound
/// both leave text search, and the count names both.
#[test]
fn skip_counts_the_selected_files_text_search_leaves_out() -> TestResult {
    let directory = large_tree()?;
    let service = service_under(directory.path(), LargeFileStrategy::Skip)?;
    let result = service.search(
        &params(json!({"pattern": "harbor \\w+", "target": "file"}))?,
        &StoreAnswer::identifier_only(),
    )?;
    assert!(result.results.is_empty(), "{:?}", located(&result));
    assert!(
        result.warnings.iter().any(|warning| matches!(
            warning,
            ReadWarning::LargeFileSkipped { skipped: 2, detail } if detail.contains("large_files")
        )),
        "{:?}",
        result.warnings
    );
    let narrowed = service.search(
        &params(json!({"pattern": "beacon", "paths": {"include": ["lib.rs"]}}))?,
        &StoreAnswer::identifier_only(),
    )?;
    assert!(
        !narrowed
            .warnings
            .iter()
            .any(|warning| matches!(warning, ReadWarning::LargeFileSkipped { .. })),
        "a selection reaching no skipped file carries no count: {:?}",
        narrowed.warnings
    );
    let symbol = service.lookup_symbol(&serde_json::from_value(json!({"name": "wide"}))?)?;
    assert_eq!(
        symbol.hits.len(),
        1,
        "a skipped file's declaration still answers"
    );
    Ok(())
}
