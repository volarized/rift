//! Retains every producer page before graph evaluation.

use std::pin::Pin;

use rift_error::{RiftError, errors};
use rift_protocol::context::PublicationAgreement;
use rift_protocol::read::{PAGE_LIMIT_MAX, SearchParams, SearchParamsTarget, SearchResult};
use rift_protocol::search_read::{SearchReadResult, SearchUnavailable};
use rift_protocol::symbol_read::SymbolUnavailableReason;
use rift_search::sparql::RetrievalSelection;
use rift_server::{PatternBounds, SearchRows};

use super::{RiftMcp, ToolFailure, edges::coverage_failure, read_failure};
use crate::server::ResolvedWorkspace;
use crate::validation::INDEX_CAPTURE_ATTEMPTS_MAX;

/// One page of a search a query runs, while it is read.
type RetrievalPage<'read> = Pin<
    Box<
        dyn Future<Output = Result<(SearchReadResult, PublicationAgreement), ToolFailure>>
            + Send
            + 'read,
    >,
>;

impl RiftMcp {
    /// Runs one search of a query. `compared` is the publication the query compared with
    /// the tree and compares again once its searches are done; see
    /// [`RiftMcp::current_search_inputs`].
    pub(super) async fn query_retrieval(
        &self,
        selection: &RetrievalSelection,
        compared: Option<&ResolvedWorkspace>,
    ) -> Result<Result<(Box<SearchResult>, PublicationAgreement), SearchUnavailable>, ToolFailure>
    {
        if let Some(plan) = crate::server::request_plan::service_plan(selection) {
            let mut selected = selection.clone();
            selected.context = Some(plan.context.clone().without_owner());
            return plan
                .run(
                    plan.server
                        .query_retrieval_selected(&selected, None, Some(&plan)),
                )
                .await;
        }
        self.query_retrieval_selected(selection, compared, None)
            .await
    }

    async fn query_retrieval_selected(
        &self,
        selection: &RetrievalSelection,
        compared: Option<&ResolvedWorkspace>,
        planned: Option<&crate::server::request_plan::RepositoryRequestPlan>,
    ) -> Result<Result<(Box<SearchResult>, PublicationAgreement), SearchUnavailable>, ToolFailure>
    {
        let mut request = selection.request.clone();
        if let Some(context) = &selection.context {
            rift_protocol::identity::candidate_context(Some(context)).map_err(read_failure)?;
            let commit = match planned {
                Some(plan) => plan.revision()?,
                None => {
                    self.call_context(Some(context))
                        .await
                        .map_err(read_failure)?
                        .0
                }
            };
            // A release names no tree of the project, so a search under a package context
            // reads the served files; the query checks the release against the recorded one.
            request.revision = if request.scope == rift_protocol::read::SearchScope::Global
                && context.package().is_some()
            {
                rift_protocol::identity::candidate_context(Some(context))
                    .map_err(read_failure)?
                    .1
            } else {
                commit
            };
            if let Some(profile) = context.profile() {
                request.scope = rift_protocol::read::SearchScope::ProfileLocal {
                    name: profile.to_owned(),
                };
            }
        }
        selection.restrict_files(&mut request);
        // The named type splits the compiler's check for `Send`: a query down to the engine
        // reads of its search nests deeper than the compiler follows.
        let read = |request| -> RetrievalPage<'_> {
            Box::pin(self.graph_search_over(request, SearchRows::Every, compared))
        };
        Box::pin(collect_retrieval(request, 0, read_failure, read)).await
    }
}

/// Acquires every page selected by a producer, preserving its retained view and publication.
///
/// The pages of an answer without a view must name one revision and one count of hits. When
/// the tree moves between two of them, the pages are read again from the first, at most
/// [`INDEX_CAPTURE_ATTEMPTS_MAX`] times in all. File matches from earlier projects
/// count against the same limit as the pages read here.
pub(crate) async fn collect_retrieval<E, F>(
    mut request: SearchParams,
    previous: u64,
    map_error: impl Fn(RiftError) -> E,
    mut read: impl FnMut(SearchParams) -> F,
) -> Result<Result<(Box<SearchResult>, PublicationAgreement), SearchUnavailable>, E>
where
    F: std::future::Future<Output = Result<(SearchReadResult, PublicationAgreement), E>>,
{
    request.max_results = Some(PAGE_LIMIT_MAX);
    request.page = 1;
    let mut held: Option<Box<SearchResult>> = None;
    let mut publication = PublicationAgreement::default();
    let mut attempts = 1;
    let mut matches = previous;
    let mut bounds = PatternBounds::default();
    loop {
        let (result, observed) = Box::pin(read(request.clone())).await?;
        if let Err(reason) = publication.join(&observed) {
            return Ok(Err(SearchUnavailable::Unavailable {
                reason: reason.reason(),
                view: None,
                warnings: Vec::new(),
            }));
        }
        let mut page = match result {
            SearchReadResult::Results(page) => page,
            SearchReadResult::Unavailable(reason) => return Ok(Err(reason)),
        };
        crate::output::record_warnings(&mut page.warnings);
        if held.as_deref().is_some_and(|held| tree_moved(held, &page)) {
            if attempts == INDEX_CAPTURE_ATTEMPTS_MAX {
                return Err(map_error(moved_failure()));
            }
            attempts += 1;
            matches = previous;
            bounds = PatternBounds::default();
            held = None;
            publication = PublicationAgreement::default();
            request.page = 1;
            continue;
        }
        if let Some(reason) = page_failure(&request, &page, held.as_deref()) {
            return Ok(Err(unavailable(reason, page)));
        }
        if request.pattern.is_some() && request.target != SearchParamsTarget::Symbol {
            if request.target == SearchParamsTarget::File {
                bounds
                    .check_matches(previous.saturating_add(page.pagination.total))
                    .map_err(&map_error)?;
            }
            matches = matches.saturating_add(crate::global::file_matches(&page.results));
            bounds.check_matches(matches).map_err(&map_error)?;
        }
        if request.pattern.is_some() {
            for source in page.results.iter().filter_map(|hit| hit.source.as_ref()) {
                bounds.retain_source(source.len()).map_err(&map_error)?;
            }
        }
        let next = request
            .page
            .checked_add(1)
            .ok_or_else(|| map_error(coverage_failure()))?;
        let more = next <= page.pagination.pages;
        let pinned =
            page.view.is_some() || page.revision.is_some() || publication.evidence().is_some();
        if more && !pinned {
            return Err(map_error(unpinned_failure(page.pagination.total)));
        }
        if more && page.results.is_empty() {
            return Ok(Err(unavailable(
                SymbolUnavailableReason::NoResultsFound,
                page,
            )));
        }
        hold_page(&mut held, &mut request, page);
        if !more {
            return held
                .map(|held| Ok((held, publication)))
                .ok_or_else(|| map_error(coverage_failure()));
        }
        request.page = next;
    }
}

/// Whether `page`, of an answer without a view, was read from another tree than `held`.
fn tree_moved(held: &SearchResult, page: &SearchResult) -> bool {
    held.view.is_none()
        && page.view.is_none()
        && (page.revision != held.revision || page.pagination.total != held.pagination.total)
}

/// The failure of a search whose project changed between its pages on every attempt.
fn moved_failure() -> RiftError {
    errors::server::read_unavailable()
        .operation("search")
        .detail("the project kept changing while the pages of the search were read")
        .error()
}

/// The refusal of a comparison whose `total` hits fill several pages: they name no tree
/// that would show all pages come from the same one.
fn unpinned_failure(total: u64) -> RiftError {
    errors::server::read_invalid()
        .field("change")
        .violation(format!(
            "it finds {total} hits and this read holds at most {PAGE_LIMIT_MAX}; select fewer \
             files with `paths`"
        ))
        .error()
}

/// Why one acquired page cannot join the held ones: it answers another page or another
/// view.
fn page_failure(
    request: &SearchParams,
    page: &SearchResult,
    held: Option<&SearchResult>,
) -> Option<SymbolUnavailableReason> {
    let moved = page.pagination.page != request.page
        || held.is_some_and(|held| {
            page.view != held.view || page.pagination.pages != held.pagination.pages
        });
    if moved {
        return Some(SymbolUnavailableReason::ViewContext);
    }
    None
}

/// Adds `page` to the held rows, pinning later pages to the view the first one names.
fn hold_page(
    held: &mut Option<Box<SearchResult>>,
    request: &mut SearchParams,
    mut page: Box<SearchResult>,
) {
    if let Some(held) = held {
        held.results.append(&mut page.results);
        for warning in page.warnings {
            if !held.warnings.contains(&warning) {
                held.warnings.push(warning);
            }
        }
    } else {
        request.view = page.view.as_ref().map(|view| view.id.clone());
        *held = Some(page);
    }
}

fn unavailable(reason: SymbolUnavailableReason, page: Box<SearchResult>) -> SearchUnavailable {
    SearchUnavailable::Unavailable {
        reason,
        view: page.view,
        warnings: page.warnings,
    }
}

#[cfg(test)]
mod tests {
    use rift_protocol::read::ReadWarning;

    #[tokio::test]
    async fn a_producer_diagnostic_logs_beside_the_answered_rows() {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()
            .expect("recorder");
        let result = super::collect_retrieval(
            serde_json::from_value(serde_json::json!({"query":"beacon"})).expect("selection"),
            0,
            |error| error,
            |_request| async {
                let mut page = page_of(3, 1, 1);
                page.warnings = vec![ReadWarning::GlobalAccessDisabled];
                Ok((
                    super::SearchReadResult::Results(Box::new(page)),
                    super::PublicationAgreement::Unread,
                ))
            },
        )
        .await
        .expect("acquisition")
        .expect("producer rows");
        assert_eq!(result.0.results.len(), 3);
        assert!(drain.queued_records().iter().any(|record| {
            record.message() == "read warning" && record.fields().contains("global_access_disabled")
        }));
    }

    /// The authored search example, `rows` hits long, as page `page` of `pages`.
    fn page_of(rows: usize, page: u64, pages: u64) -> rift_protocol::read::SearchResult {
        let schema = schemars::schema_for!(rift_protocol::read::SearchResult);
        let example = schema
            .get("examples")
            .and_then(|examples| examples.get(0))
            .cloned()
            .expect("the model states an example");
        let mut result: rift_protocol::read::SearchResult =
            serde_json::from_value(example).expect("the example is a search result");
        let hit = result.results[0].clone();
        result.results = vec![hit; rows];
        result.pagination.page = page;
        result.pagination.pages = pages;
        result.view = Some(
            serde_json::from_value(serde_json::json!({
                "id": "view.fixture",
                "expires_at": "2099-01-01T00:00:00Z"
            }))
            .expect("a captured view"),
        );
        result
    }

    #[tokio::test]
    async fn retrieval_keeps_every_row_across_all_producer_pages() {
        for pages in [2_u64, 65, 256] {
            let request = serde_json::from_value(
                serde_json::json!({"query": "load_config", "max_results": 1}),
            )
            .expect("selection");
            let held = super::collect_retrieval(
                request,
                0,
                |error| error.to_string(),
                |params| async move {
                    Ok::<_, String>((
                        super::SearchReadResult::Results(Box::new(page_of(3, params.page, pages))),
                        super::PublicationAgreement::Unread,
                    ))
                },
            )
            .await
            .expect("read")
            .expect("available")
            .0;
            assert_eq!(
                held.results.len(),
                usize::try_from(pages).expect("pages") * 3
            );
        }
    }
    /// The tree revision of the fixture's `serial`-th state.
    fn tree(serial: usize) -> String {
        format!("0123456789abcdef.{serial}")
    }

    /// What two pages collect when they carry no view and the `read`-th read, from 1, names
    /// the revision `revision_of` gives it, beside the pages read.
    async fn collected_without_view(
        revision_of: impl Fn(usize) -> Option<String>,
    ) -> (Result<Box<super::SearchResult>, super::RiftError>, Vec<u64>) {
        let mut pages = Vec::new();
        let collected = super::collect_retrieval(
            serde_json::from_value(serde_json::json!({"pattern": "load"})).expect("selection"),
            0,
            |error| error,
            |request| {
                pages.push(request.page);
                let mut page = page_of(3, request.page, 2);
                page.view = None;
                page.revision = revision_of(pages.len())
                    .map(|revision| serde_json::from_value(revision.into()).expect("revision"));
                std::future::ready(Ok((
                    super::SearchReadResult::Results(Box::new(page)),
                    super::PublicationAgreement::Unread,
                )))
            },
        )
        .await;
        let answer = collected.map(|held| held.expect("pages without a view answer or fail").0);
        (answer, pages)
    }

    /// Pages that name one revision are one answer. A page of another revision starts the
    /// read again from page 1, and a tree that moves on every attempt fails as a read the
    /// caller can repeat, never as a search without results.
    #[tokio::test]
    async fn pages_without_a_view_answer_from_one_revision() {
        let moved_once = |read| Some(tree(if read == 1 { 1 } else { 2 }));
        let (still, still_pages) = collected_without_view(|_| Some(tree(1))).await;
        let (moved, moved_pages) = collected_without_view(moved_once).await;
        for (held, revision) in [(still, tree(1)), (moved, tree(2))] {
            let held = held.expect("an answer from one revision");
            assert_eq!(held.revision.map(|held| held.to_string()), Some(revision));
            assert_eq!(held.results.len(), 6);
        }
        assert_eq!(still_pages, [1, 2]);
        assert_eq!(moved_pages, [1, 2, 1, 2]);

        let (answer, pages) = collected_without_view(|read| Some(tree(read))).await;
        let failure = answer.expect_err("the tree never stood still");
        assert_eq!(
            failure.slug(),
            super::errors::server::read_unavailable::SLUG
        );
        assert_eq!(pages, [1, 2, 1, 2, 1, 2]);
    }

    /// Several pages that name no tree at all are refused with the way to get fewer hits.
    #[tokio::test]
    async fn several_pages_naming_no_tree_are_refused() {
        let (answer, pages) = collected_without_view(|_| None).await;
        let failure = answer.expect_err("nothing shows the pages belong together");
        assert_eq!(failure.slug(), super::errors::server::read_invalid::SLUG);
        assert!(failure.to_string().contains("`paths`"), "{failure}");
        assert_eq!(pages, [1]);
    }

    /// What a query collects from a search that answers `total` hits in one page.
    async fn collected_total(
        selection: serde_json::Value,
        total: u64,
    ) -> Result<Box<super::SearchResult>, super::RiftError> {
        super::collect_retrieval(
            serde_json::from_value(selection).expect("selection"),
            0,
            |error| error,
            |_request| {
                let mut page = page_of(3, 1, 1);
                page.pagination.total = total;
                std::future::ready(Ok((
                    super::SearchReadResult::Results(Box::new(page)),
                    super::PublicationAgreement::Unread,
                )))
            },
        )
        .await
        .map(|held| held.expect("the search answers or fails").0)
    }

    /// More matches of a pattern than one query holds are refused with their count and how to
    /// get fewer. The bound itself still answers, and so does a search for symbols.
    #[tokio::test]
    async fn more_matches_than_one_query_holds_are_refused_by_name() {
        let past = super::PatternBounds::PATTERN_MATCHES_MAX + 1;
        let files = serde_json::json!({"pattern": "load", "target": "file"});
        let symbols = serde_json::json!({"pattern": "load", "target": "symbol"});

        let failure = collected_total(files.clone(), past)
            .await
            .expect_err("the matches pass the bound");
        assert_eq!(failure.slug(), super::errors::server::read_invalid::SLUG);
        let message = failure.to_string();
        for named in ["pattern", &past.to_string(), "narrow the pattern"] {
            assert!(message.contains(named), "{named}: {message}");
        }
        for (selection, total) in [
            (files, super::PatternBounds::PATTERN_MATCHES_MAX),
            (symbols, past),
        ] {
            let held = collected_total(selection, total).await.expect("an answer");
            assert_eq!(held.results.len(), 3);
        }
    }

    #[tokio::test]
    async fn a_pattern_page_counts_file_hits_apart_from_declarations() {
        let all = serde_json::json!({"pattern": "load", "target": "all"});
        let page = collected_total(all, super::PatternBounds::PATTERN_MATCHES_MAX + 1)
            .await
            .expect("declarations can take the row count past the match limit");
        assert_eq!(page.results.len(), 3);
    }

    #[tokio::test]
    async fn file_matches_from_earlier_projects_count_before_another_page() {
        let request =
            serde_json::from_value(serde_json::json!({"pattern": "load"})).expect("selection");
        let mut pages = Vec::new();
        let refusal = super::collect_retrieval(
            request,
            super::PatternBounds::PATTERN_MATCHES_MAX - 1,
            |error| error,
            |request| {
                pages.push(request.page);
                let mut page = page_of(3, request.page, 3);
                page.results[0].hit = rift_protocol::read::SearchHitTarget::File {
                    size: 12,
                    languages: Vec::new(),
                };
                std::future::ready(Ok((
                    super::SearchReadResult::Results(Box::new(page)),
                    super::PublicationAgreement::Unread,
                )))
            },
        )
        .await
        .expect_err("the second file match exceeds the limit");
        assert_eq!(pages, [1, 2]);
        assert_eq!(refusal.slug(), super::errors::server::read_invalid::SLUG);
    }

    #[tokio::test]
    async fn collection_reads_every_published_page() {
        for (pages, rows) in [(2_u64, 1001_usize), (65, 1), (256, 1)] {
            let request =
                serde_json::from_value(serde_json::json!({"query":"load_config"})).expect("search");
            let result = super::collect_retrieval(
                request,
                0,
                |error| error,
                |params| async move {
                    Ok((
                        super::SearchReadResult::Results(Box::new(page_of(
                            rows,
                            params.page,
                            pages,
                        ))),
                        super::PublicationAgreement::Unread,
                    ))
                },
            )
            .await
            .expect("read")
            .expect("available")
            .0;
            assert_eq!(
                result.results.len(),
                usize::try_from(pages).expect("pages") * rows
            );
        }
    }
}

#[cfg(test)]
mod publication_tests {
    use super::super::{AcquiredAdjacency, AcquiredRetrieval, accept_acquired_publications};
    use rift_protocol::context::{PublicationAgreement, PublicationEvidence, SelectionUnavailable};

    #[tokio::test]
    async fn retrieval_pages_require_publication_agreement_before_retaining_rows() {
        for (next, expected) in [
            (("analyzer-v1", "corpus-v1"), None),
            (
                ("analyzer-v1", "corpus-v2"),
                Some(SelectionUnavailable::Stale.reason()),
            ),
            (
                ("analyzer-v2", "corpus-v1"),
                Some(SelectionUnavailable::Stale.reason()),
            ),
        ] {
            let result = super::collect_retrieval(
                serde_json::from_value(serde_json::json!({"pattern":"beacon"})).expect("selection"),
                0,
                |error| error,
                |request| async move {
                    let (analyzer, corpus) = if request.page == 1 {
                        ("analyzer-v1", "corpus-v1")
                    } else {
                        next
                    };
                    let publication = PublicationAgreement::Read(
                        PublicationEvidence::new(analyzer, corpus).expect("evidence"),
                    );
                    let page = serde_json::from_value(serde_json::json!({
                        "view":{"id":"held.page","expires_at":"2099-01-01T00:00:00Z"},
                        "results":[{"hit":{"target":"file","size":1},"path":"lib.rs"}],
                        "pagination":{"page":request.page,"pages":2,"max_results":1,"total":2}
                    }))
                    .expect("page");
                    Ok((
                        super::SearchReadResult::Results(Box::new(page)),
                        publication,
                    ))
                },
            )
            .await
            .expect("acquisition");
            match (result, expected) {
                (Ok((held, publication)), None) => {
                    assert_eq!(held.results.len(), 2);
                    assert!(publication.evidence().is_some());
                }
                (
                    Err(rift_protocol::search_read::SearchUnavailable::Unavailable {
                        reason, ..
                    }),
                    Some(expected),
                ) => assert_eq!(reason, expected),
                (result, expected) => panic!("expected {expected:?}, got {result:?}"),
            }
        }
    }

    #[test]
    fn inventory_change_between_empty_retrieval_and_adjacency_refuses_exact_evaluation() {
        let publication = |corpus| {
            PublicationAgreement::Read(
                PublicationEvidence::new("analyzer-v1", corpus).expect("covering revision"),
            )
        };
        for empty in [false, true] {
            let rows = if empty {
                serde_json::json!([])
            } else {
                serde_json::json!([{"hit":{"target":"file","size":1},"path":"lib.rs"}])
            };
            let result = serde_json::from_value(serde_json::json!({
                "results":rows,
                "pagination":{"page":1,"pages":usize::from(!empty),"max_results":10,"total":usize::from(!empty)}
            })).expect("complete retrieval");
            let retrieved = AcquiredRetrieval {
                result: Some(Box::new(result)),
                flows: None,
                flow_view: None,
                publication: publication("corpus-v1"),
            };
            let mut acquired = AcquiredAdjacency::default();
            acquired.publication = publication("corpus-v2");
            assert_eq!(
                accept_acquired_publications(&acquired, None, std::slice::from_ref(&retrieved)),
                Err(SelectionUnavailable::Stale)
            );
            acquired.publication = publication("corpus-v1");
            assert_eq!(
                accept_acquired_publications(&acquired, None, std::slice::from_ref(&retrieved)),
                Ok(())
            );
            acquired.publication = PublicationAgreement::Unread;
            assert_eq!(
                accept_acquired_publications(&acquired, None, &[retrieved]),
                Ok(())
            );
        }
    }
}
