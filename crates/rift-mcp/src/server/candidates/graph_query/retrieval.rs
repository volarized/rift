//! Retains every selected producer page before graph evaluation.

use rift_error::RiftError;
use rift_protocol::context::PublicationAgreement;
use rift_protocol::read::{PAGE_LIMIT_MAX, ReadWarning, SearchParams, SearchResult};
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
        Box::pin(collect_retrieval(
            selection.request.clone(),
            read_failure,
            |request| self.graph_search(request, true),
        ))
        .await
    }
}

/// Acquires every selected producer page at one publication before graph evaluation.
pub(crate) async fn collect_retrieval<E, F>(
    mut request: SearchParams,
    map_error: impl Fn(RiftError) -> E,
    mut read: impl FnMut(SearchParams) -> F,
) -> Result<Result<(Box<SearchResult>, PublicationAgreement), SearchUnavailable>, E>
where
    F: std::future::Future<Output = Result<(SearchReadResult, PublicationAgreement), E>>,
{
    let one_page = request.max_results.is_some() || request.page != 1;
    if !one_page {
        request.max_results = Some(PAGE_LIMIT_MAX);
    }
    let mut held: Option<Box<SearchResult>> = None;
    let mut publication = PublicationAgreement::default();
    loop {
        let (result, observed) = read(request.clone()).await?;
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
        log_producer_bounds(&mut page.warnings);
        if let Some(reason) = page_failure(&request, &page, held.as_deref()) {
            return Ok(Err(unavailable(reason, page)));
        }
        let next = request
            .page
            .checked_add(1)
            .ok_or_else(|| map_error(coverage_failure()))?;
        let more = !one_page && next <= page.pagination.pages;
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
/// view, or a warning says the facts it selects are missing.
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
    retrieval_coverage_for(
        page.warnings.iter(),
        request.view.is_none() && request.revision.is_none(),
    )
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

/// Moves the producer's bound reports out of `warnings` into the operator log: a read
/// result carries no partial-answer marker, and the producer owns its bound.
fn log_producer_bounds(warnings: &mut Vec<ReadWarning>) {
    warnings.retain(|warning| {
        let bound = is_producer_bound(warning);
        if bound {
            rift_tracing::warn!(
                component = "search",
                operation = "search.retrieval",
                warning = ?warning,
                "a search producer reported a bound on the rows it selected"
            );
        }
        !bound
    });
}

/// Whether `warning` reports that a producer stopped at one of its own bounds.
fn is_producer_bound(warning: &ReadWarning) -> bool {
    matches!(
        warning,
        ReadWarning::ResultsTruncated { .. }
            | ReadWarning::LexicalRankingTruncated { .. }
            | ReadWarning::PatternMatchesTruncated { .. }
            | ReadWarning::QueryNarrowed { .. }
            | ReadWarning::ChangeTruncated { .. }
    )
}

fn unavailable(reason: SymbolUnavailableReason, page: Box<SearchResult>) -> SearchUnavailable {
    SearchUnavailable::Unavailable {
        reason,
        view: page.view,
        warnings: page.warnings,
    }
}

#[cfg(test)]
fn retrieval_coverage(warnings: &[ReadWarning], current: bool) -> Option<SymbolUnavailableReason> {
    retrieval_coverage_for(warnings.iter(), current)
}

pub(crate) fn retrieval_coverage_for<'warning>(
    warnings: impl Iterator<Item = &'warning ReadWarning>,
    current: bool,
) -> Option<SymbolUnavailableReason> {
    let mut preparing = false;
    let mut incomplete = false;
    for warning in warnings {
        if failed_retrieval(warning) {
            return Some(SymbolUnavailableReason::ReadFailed);
        }
        if !incomplete_retrieval(warning) {
            continue;
        }
        if current && matches!(warning, ReadWarning::PatternIndexPreparing { .. }) {
            preparing = true;
        } else {
            incomplete = true;
        }
    }
    if incomplete {
        Some(SymbolUnavailableReason::NoResultsFound)
    } else {
        preparing.then_some(SymbolUnavailableReason::IndexPreparing)
    }
}

/// Whether `warning` names a global API read that failed: the answer lacks the package
/// hits because the request failed, not because the index lacks them.
fn failed_retrieval(warning: &ReadWarning) -> bool {
    matches!(
        warning,
        ReadWarning::GlobalApiUnavailable { .. }
            | ReadWarning::GlobalPublicationIncompatible { .. }
            | ReadWarning::GlobalResponseInvalid { .. }
    )
}

/// Whether `warning` leaves the selected producer pages short of the facts they select.
///
/// A `package_substituted` entry is answered completely from the nearest collected release,
/// so it leaves nothing out.
fn incomplete_retrieval(warning: &ReadWarning) -> bool {
    if let ReadWarning::PackageContextDegraded { resolver, .. } = warning {
        return resolver.split('/').next() != Some(rift_dependency::STANDARD_LIBRARY_MANAGER);
    }
    matches!(
        warning,
        ReadWarning::StaleIndex { .. }
            | ReadWarning::LexicalRankingUnavailable { .. }
            | ReadWarning::PatternIndexPreparing { .. }
            | ReadWarning::HistoryStoreFilling { .. }
            | ReadWarning::GlobalAccessDisabled
            | ReadWarning::GlobalPageWarning { .. }
            | ReadWarning::PackageAbsent { .. }
            | ReadWarning::PackageRequirementAbsent { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::{ReadWarning, SymbolUnavailableReason, incomplete_retrieval, retrieval_coverage};

    #[test]
    fn pattern_preparation_is_retryable_only_for_current_reads() {
        let preparing = ReadWarning::PatternIndexPreparing {
            prepared: 1,
            total: 2,
            detail: "fixture".to_owned(),
        };
        assert_eq!(
            retrieval_coverage(std::slice::from_ref(&preparing), true),
            Some(SymbolUnavailableReason::IndexPreparing)
        );
        assert_eq!(
            retrieval_coverage(std::slice::from_ref(&preparing), false),
            Some(SymbolUnavailableReason::NoResultsFound)
        );
        // D37: a producer bound is no missing fact, so preparation beside it stays
        // retryable, and preparation beside a missing fact still refuses.
        assert_eq!(
            retrieval_coverage(
                &[
                    preparing.clone(),
                    ReadWarning::LexicalRankingTruncated { matches_max: 1 }
                ],
                true,
            ),
            Some(SymbolUnavailableReason::IndexPreparing)
        );
        assert_eq!(
            retrieval_coverage(&[preparing, ReadWarning::GlobalAccessDisabled], true),
            Some(SymbolUnavailableReason::NoResultsFound)
        );
    }

    /// D37 (#713): every producer bound leaves the retrieval answering what it returned.
    #[test]
    fn producer_bound_does_not_refuse_search() {
        for bound in [
            ReadWarning::ResultsTruncated { results_max: 1000 },
            ReadWarning::LexicalRankingTruncated { matches_max: 1000 },
            ReadWarning::QueryNarrowed { terms_max: 4 },
        ] {
            assert!(super::is_producer_bound(&bound), "{bound:?}");
            assert!(!incomplete_retrieval(&bound), "{bound:?}");
            assert_eq!(
                retrieval_coverage(std::slice::from_ref(&bound), true),
                None,
                "{bound:?}"
            );
            assert_eq!(
                retrieval_coverage(std::slice::from_ref(&bound), false),
                None,
                "{bound:?}"
            );
        }
    }

    fn substituted() -> ReadWarning {
        ReadWarning::PackageSubstituted {
            entry: rift_protocol::dependencies::PackageContextEntry::new(
                "cargo",
                "tokio",
                rift_protocol::dependencies::PackageSelector::Version("1.47.1".to_owned()),
                rift_protocol::dependencies::PackageAvailability::Canonical,
            ),
            package: rift_protocol::read::PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "tokio".to_owned(),
                version: "1.51.3".to_owned(),
            },
        }
    }

    #[test]
    fn a_substituted_release_answers_completely() {
        assert_eq!(retrieval_coverage(&[substituted()], true), None);
        assert_eq!(
            retrieval_coverage(
                &[
                    substituted(),
                    ReadWarning::PackageAbsent {
                        package: rift_protocol::read::PackageIdentity {
                            manager: "cargo".to_owned(),
                            registry: "crates.io".to_owned(),
                            name: "missing-helper".to_owned(),
                            version: "0.1.0".to_owned(),
                        },
                    },
                ],
                true,
            ),
            Some(SymbolUnavailableReason::NoResultsFound),
            "an absent package still leaves its hits out"
        );
    }

    #[test]
    fn a_failed_global_read_is_not_missing_coverage() {
        use rift_protocol::read::GlobalFailureClass;
        for failed in [
            ReadWarning::GlobalApiUnavailable {
                failure_class: GlobalFailureClass::RetryExhausted,
            },
            ReadWarning::GlobalResponseInvalid {
                failure_class: GlobalFailureClass::InvalidResponse,
            },
            ReadWarning::GlobalPublicationIncompatible {
                failure_class: GlobalFailureClass::CorpusRevision,
            },
        ] {
            assert_eq!(
                retrieval_coverage(
                    &[
                        ReadWarning::LexicalRankingTruncated { matches_max: 1 },
                        failed.clone()
                    ],
                    true,
                ),
                Some(SymbolUnavailableReason::ReadFailed),
                "{failed:?}"
            );
        }
    }

    #[test]
    fn runtime_probe_does_not_invalidate_ranked_package_coverage() {
        for (resolver, incomplete) in [("stdlib/python", false), ("stdlib", false), ("uv", true)] {
            let warning = ReadWarning::PackageContextDegraded {
                resolver: resolver.to_owned(),
                reason: "fixture context unavailable".to_owned(),
            };
            assert_eq!(incomplete_retrieval(&warning), incomplete, "{resolver}");
        }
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
        result.warnings = vec![ReadWarning::ResultsTruncated { results_max: 1000 }];
        result.view = Some(
            serde_json::from_value(serde_json::json!({
                "id": "view.fixture",
                "expires_at": "2099-01-01T00:00:00Z"
            }))
            .expect("a captured view"),
        );
        result
    }

    /// Reads all producer pages.
    fn retrieve(pages: u64, rows: usize) -> Result<Box<rift_protocol::read::SearchResult>, String> {
        let request: rift_protocol::read::SearchParams =
            serde_json::from_value(serde_json::json!({"query": "load_config"})).expect("a search");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let collected = runtime.block_on(super::collect_retrieval(
            request,
            |error| error.to_string(),
            |params: rift_protocol::read::SearchParams| async move {
                Ok::<_, String>((
                    super::SearchReadResult::Results(Box::new(page_of(rows, params.page, pages))),
                    super::PublicationAgreement::Unread,
                ))
            },
        ));
        match collected {
            Ok(Ok((held, _))) => Ok(held),
            Ok(Err(unavailable)) => Err(format!("{unavailable:?}")),
            Err(error) => Err(error),
        }
    }

    #[test]
    fn producer_pages_preserve_every_ranked_input() {
        for (pages, rows) in [(3_u64, 3_usize), (65, 1), (129, 2)] {
            let held = retrieve(pages, rows).expect("complete producer publication");
            assert_eq!(
                held.results.len(),
                usize::try_from(pages).expect("fits") * rows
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
