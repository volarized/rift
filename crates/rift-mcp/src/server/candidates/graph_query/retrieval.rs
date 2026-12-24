//! Retains every producer page before graph evaluation.

use rift_error::RiftError;
use rift_protocol::context::PublicationAgreement;
use rift_protocol::read::{PAGE_LIMIT_MAX, SearchParams, SearchResult};
use rift_protocol::search_read::{SearchReadResult, SearchUnavailable};
use rift_protocol::symbol_read::SymbolUnavailableReason;
use rift_search::sparql::RetrievalSelection;

use super::{RiftMcp, ToolFailure, edges::coverage_failure, read_failure};

impl RiftMcp {
    pub(super) async fn query_retrieval(
        &self,
        selection: &RetrievalSelection,
    ) -> Result<Result<(Box<SearchResult>, PublicationAgreement), SearchUnavailable>, ToolFailure>
    {
        let mut request = selection.request.clone();
        if let Some(context) = &selection.context {
            rift_protocol::identity::candidate_context(Some(context)).map_err(read_failure)?;
            let (commit, _) = self
                .call_context(Some(context))
                .await
                .map_err(read_failure)?;
            // A release names no tree of the project, so a search under a package context
            // reads the served files; the query checks the release against the recorded one.
            request.revision = commit;
            if let Some(profile) = context.profile() {
                request.scope = rift_protocol::read::SearchScope::ProfileLocal {
                    name: profile.to_owned(),
                };
            }
        }
        Box::pin(collect_retrieval(request, read_failure, |request| {
            self.graph_search(request)
        }))
        .await
    }
}

/// Acquires every page selected by a producer, preserving its retained view and publication.
pub(crate) async fn collect_retrieval<E, F>(
    mut request: SearchParams,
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
        if let Some(reason) = page_failure(&request, &page, held.as_deref()) {
            return Ok(Err(unavailable(reason, page)));
        }
        let next = request
            .page
            .checked_add(1)
            .ok_or_else(|| map_error(coverage_failure()))?;
        let more = next <= page.pagination.pages;
        if more && (page.view.is_none() || page.results.is_empty()) {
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
    #[tokio::test]
    async fn collection_reads_every_published_page() {
        for (pages, rows) in [(2_u64, 1001_usize), (65, 1), (256, 1)] {
            let request =
                serde_json::from_value(serde_json::json!({"query":"load_config"})).expect("search");
            let result = super::collect_retrieval(
                request,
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
                result: Box::new(result),
                flows: None,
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
