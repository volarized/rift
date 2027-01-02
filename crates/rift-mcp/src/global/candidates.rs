use std::collections::BTreeMap;
use std::sync::Arc;

use rift_error::{RiftError, errors};
use rift_protocol::context::PublicationAgreement;
use rift_protocol::read::{SearchHit, SearchHitTarget, SearchParams, SearchResult};
use rift_protocol::symbol_read::CapturedView;
use rift_ranking::{
    DocumentIdentity, QueryPhase, RankingInput, RankingInputKind, RankingWeights, fuse,
};
use rift_server::SearchCandidateInputs;
use serde::{Deserialize, Serialize};

/// Limit on one message between projects. Retained searches use `RetainedViewLimits`.
pub(crate) const CANDIDATE_BYTES_MAX: usize = crate::transport::INBOUND_FRAME_BYTES_MAX;

/// Encodes `hits`, the hits of `searched`, in at most `limit` bytes.
///
/// # Errors
/// Returns `search_hits_too_large` for hits past the bound, and `answer_structure_failed`
/// for hits that do not encode.
pub(crate) fn bounded_hits(
    hits: &impl Serialize,
    limit: usize,
    searched: &str,
) -> Result<Vec<u8>, RiftError> {
    crate::proxy::encode_bounded(hits, limit).map_err(|source| {
        // The bounded buffer refuses a write, which reads as an input or output failure.
        if source.is_io() {
            errors::mcp::search_hits_too_large()
                .limit(limit)
                .searched(searched)
                .error()
        } else {
            errors::mcp::answer_structure_failed()
                .source(source)
                .error()
        }
    })
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SavedCandidateBackend {
    pub(crate) text_revision: Option<rift_protocol::revision::Revision>,
    pub(crate) namespace: Option<rift_protocol::identity::SymbolNamespace>,
    pub(crate) backend: String,
    pub(crate) root: String,
    pub(crate) view: CapturedView,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchCandidatePool {
    pub(crate) text_revision: Option<rift_protocol::revision::Revision>,
    pub(crate) namespace: Option<rift_protocol::identity::SymbolNamespace>,
    pub(crate) backend: String,
    pub(crate) root: String,
    pub(crate) view: CapturedView,
    /// The revision a project pool was captured at; absent for package candidates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) revision: Option<rift_protocol::revision::Revision>,
    /// Covering publication evidence, retained even when the candidate orders are empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) publication: Option<rift_protocol::context::PublicationEvidence>,
    pub(crate) inputs: SearchCandidateInputs,
}

/// Retains package input orders and their original captured selection.
pub(crate) fn package_candidate_pool(
    params: &SearchParams,
    root: String,
    captured: super::CapturedGlobalSearchCandidates,
) -> Result<Option<SearchCandidatePool>, RiftError> {
    let Some(view) = captured.view else {
        return Ok(None);
    };
    let query = params
        .query
        .as_deref()
        .map(rift_ranking::ParsedQuery::parse)
        .transpose()?;
    let project = |candidates: Vec<SearchHit>| {
        candidates
            .into_iter()
            .map(|hit| {
                let ranked = super::ranked_search_hit(
                    rift_cloud_client::search_hit_identity(&hit)?,
                    super::candidate_fields(&hit),
                    query.as_ref(),
                    &hit,
                );
                let hit = SearchHit {
                    matched_by: Vec::new(),
                    score: None,
                    ..hit
                };
                Ok(rift_server::SearchCandidateItem {
                    ranked,
                    hit: Arc::new(hit),
                })
            })
            .collect::<Result<Vec<_>, RiftError>>()
    };
    Ok(Some(SearchCandidatePool {
        text_revision: None,
        backend: "global".to_owned(),
        namespace: None,
        root,
        view,
        revision: None,
        publication: captured.publication,
        inputs: rift_server::SearchCandidateInputs {
            precise: vec![rift_server::SearchCandidateInput {
                kind: RankingInputKind::Lexical,
                order: project(captured.candidates.precise)?,
            }],
            broad: vec![rift_server::SearchCandidateInput {
                kind: RankingInputKind::Lexical,
                order: project(captured.candidates.broad)?,
            }],
            history: Vec::new(),
            warnings: captured.candidates.warnings,
        },
    }))
}

/// Combines every captured input order, then selects the requested page.
#[cfg(test)]
fn merge_candidate_pools(
    params: &SearchParams,
    pools: &[SearchCandidatePool],
    weights: RankingWeights,
) -> Result<SearchResult, RiftError> {
    let rows = rift_server::SearchRows::Page;
    merge_candidate_rows(params, rows, pools, weights, &|| Ok(()))
}

/// Combines every captured input order, then copies the hits `rows` names. `proceed` is asked
/// before each hit is read, before the hits are sorted and before each hit is copied.
///
/// # Errors
/// Returns the refusal of `proceed`, and refuses pools that do not combine.
pub(crate) fn merge_candidate_rows(
    params: &SearchParams,
    rows: rift_server::SearchRows,
    pools: &[SearchCandidatePool],
    weights: RankingWeights,
    proceed: &dyn Fn() -> Result<(), RiftError>,
) -> Result<SearchResult, RiftError> {
    let limit = rows.limit(params)?;
    accept_publications(pools)?;
    let mut payloads: BTreeMap<_, &SearchHit> = BTreeMap::new();
    let mut precise = Vec::new();
    let mut broad = Vec::new();
    let mut history = Vec::new();
    let mut warnings = Vec::new();
    for pool in pools {
        warnings.extend(pool.inputs.warnings.iter().cloned());
        for (inputs, destination) in [
            (&pool.inputs.precise, &mut precise),
            (&pool.inputs.broad, &mut broad),
            (&pool.inputs.history, &mut history),
        ] {
            for input in inputs {
                let mut order = Vec::with_capacity(input.order.len());
                for item in &input.order {
                    proceed()?;
                    let identity = captured_identity(pool, &item.hit)?;
                    payloads.entry(identity.clone()).or_insert(&item.hit);
                    order.push(item.ranked.clone().with_identity(identity));
                }
                destination.push(RankingInput::new(input.kind, order));
            }
        }
    }
    let mut ranked = fuse(&precise, weights, QueryPhase::Precise);
    drop(precise);
    ranked.append_phase(fuse(&broad, weights, QueryPhase::Broad));
    drop(broad);
    // Retained history follows both current phases.
    if !history.is_empty() {
        ranked.append_phase(fuse(&history, weights, QueryPhase::Precise));
    }
    drop(history);
    let include_score = params.include.score;
    let mut hits: Vec<(&SearchHit, _)> = Vec::with_capacity(ranked.candidates().len());
    for candidate in ranked.candidates() {
        if let Some(hit) = payloads.get(candidate.identity()) {
            hits.push((*hit, candidate));
        }
    }
    proceed()?;
    super::order_by_search_hit(&mut hits, params.order, |ranked| ranked.0);
    let (shown, pagination) = super::page_window(hits, params.page, limit);
    let mut results = Vec::with_capacity(shown.len());
    for (hit, candidate) in shown {
        proceed()?;
        results.push(SearchHit {
            matched_by: rift_server::matched_fields(candidate),
            score: include_score.then(|| candidate.score()),
            ..hit.clone()
        });
    }
    Ok(SearchResult {
        text_revisions: Vec::new(),
        view: None,
        revision: None,
        results,
        pagination,
        warnings,
    })
}

/// The package publication the captured `pools` were read at.
///
/// # Errors
/// Refuses package candidates without publication evidence, and two publications.
pub(crate) fn captured_publication(
    pools: &[SearchCandidatePool],
) -> Result<PublicationAgreement, RiftError> {
    let mut publication = PublicationAgreement::default();
    for pool in pools.iter().filter(|pool| pool.backend == "global") {
        let evidence = pool.publication.as_ref().ok_or_else(|| {
            super::publication_failure(rift_protocol::context::SelectionUnavailable::NoResultsFound)
        })?;
        publication
            .observe(evidence)
            .map_err(super::publication_failure)?;
    }
    Ok(publication)
}

fn accept_publications(pools: &[SearchCandidatePool]) -> Result<(), RiftError> {
    let mut held = BTreeMap::new();
    for pool in pools.iter().filter(|pool| pool.backend == "global") {
        let evidence = pool.publication.as_ref().ok_or_else(|| {
            super::publication_failure(rift_protocol::context::SelectionUnavailable::NoResultsFound)
        })?;
        if let Some(previous) = held.insert(&pool.root, evidence) {
            previous
                .accept(evidence)
                .map_err(super::publication_failure)?;
        }
    }
    Ok(())
}

fn captured_identity(
    pool: &SearchCandidatePool,
    hit: &SearchHit,
) -> Result<DocumentIdentity, RiftError> {
    let object = match &hit.hit {
        SearchHitTarget::Symbol { symbol } => {
            if let Some(id) = &symbol.fqdn {
                serde_json::json!([
                    "symbol",
                    id,
                    symbol.registry,
                    symbol.origin.package,
                    symbol.origin.runtime
                ])
            } else {
                if hit.range.is_none() || (hit.path.is_none() && hit.unit.is_none()) {
                    return errors::mcp::project_hit_identity_missing()
                        .hit(&symbol.name)
                        .fail();
                }
                serde_json::json!([
                    "symbol",
                    symbol.language,
                    symbol.kind,
                    symbol.name,
                    hit.path,
                    hit.unit,
                    hit.range
                ])
            }
        }
        _ => serde_json::json!([super::ranking_identity(hit)?.as_str()]),
    };
    let key = (&pool.backend, &pool.root, &pool.view, object);
    let encoded = serde_json::to_string(&key)
        .map_err(|source| errors::mcp::forward_failed().source(source).error())?;
    Ok(DocumentIdentity::new("candidate")?.scoped(&[&encoded]))
}

#[cfg(test)]
mod tests {
    use super::{CANDIDATE_BYTES_MAX, SearchCandidatePool, merge_candidate_pools};
    use rift_protocol::read::{SearchHit, SearchParams};
    use rift_protocol::symbol_read::{CapturedView, CapturedViewId};
    use rift_ranking::{
        DocumentIdentity, FieldSet, RankedIdentity, RankingInputKind, RankingWeights,
        SearchableField,
    };
    use rift_server::{SearchCandidateInput, SearchCandidateInputs, SearchCandidateItem};
    use std::sync::Arc;

    fn pool(backend: &str, start: u64, id: Option<&str>) -> SearchCandidatePool {
        let mut symbol = serde_json::json!({"language":"rust","name":"beacon","kind":"function"});
        if let Some(id) = id {
            symbol["fqdn"] = serde_json::json!(id);
        }
        let hit: SearchHit = serde_json::from_value(serde_json::json!({
            "hit":{"target":"symbol","symbol":symbol},"path":"lib.rs",
            "range":{"start":start,"end":start+10},"line":1
        }))
        .expect("physical captured hit");
        SearchCandidatePool {
            text_revision: None,
            backend: backend.to_owned(),
            namespace: (backend != "global")
                .then_some(rift_protocol::identity::SymbolNamespace::Local),
            root: format!("/workspace/{backend}"),
            view: CapturedView {
                id: CapturedViewId::parse(if backend == "local" {
                    "local.1"
                } else {
                    "remote.2"
                })
                .expect("view"),
                expires_at: "2026-10-11T01:00:00Z".to_owned(),
            },
            revision: None,
            publication: None,
            inputs: SearchCandidateInputs {
                precise: vec![SearchCandidateInput {
                    kind: RankingInputKind::Identifier,
                    order: vec![SearchCandidateItem {
                        ranked: RankedIdentity::new(
                            DocumentIdentity::new("provider-record").expect("document"),
                            FieldSet::of(SearchableField::Name),
                        ),
                        hit: Arc::new(hit),
                    }],
                }],
                ..SearchCandidateInputs::default()
            },
        }
    }

    /// Hits that several orders rank give the same answer after they were kept and read back.
    #[test]
    fn a_kept_pool_ranks_its_hits_as_before() {
        let mut params: SearchParams =
            serde_json::from_value(serde_json::json!({"query":"beacon"})).expect("query");
        params.include.score = true;
        let mut pool = pool("local", 0, None);
        let item = |start: u64, field| {
            let mut item = pool.inputs.precise[0].order[0].clone();
            let range = Arc::make_mut(&mut item.hit).range.as_mut().expect("range");
            (range.start, range.end) = (start, start + 10);
            item.ranked = RankedIdentity::new(
                DocumentIdentity::new(format!("record-{start}")).expect("document"),
                FieldSet::of(field),
            );
            item
        };
        let (name, content) = (SearchableField::Name, SearchableField::FileContent);
        let input = |kind, order| SearchCandidateInput { kind, order };
        let precise = vec![
            input(
                RankingInputKind::Identifier,
                vec![item(20, name), item(0, name)],
            ),
            input(
                RankingInputKind::Lexical,
                vec![
                    item(20, content),
                    item(40, content),
                    item(0, content),
                    item(40, content),
                ],
            ),
        ];
        let broad = vec![input(
            RankingInputKind::Lexical,
            vec![item(60, content), item(40, content), item(20, content)],
        )];
        let history = vec![input(RankingInputKind::History, vec![item(80, name)])];
        (pool.inputs.precise, pool.inputs.broad) = (precise, broad);
        pool.inputs.history = history;
        let kept = serde_json::to_vec(&pool).expect("encoded pool");
        let restored: SearchCandidatePool = serde_json::from_slice(&kept).expect("decoded pool");
        let ranked = |pool| {
            merge_candidate_pools(&params, &[pool], RankingWeights::fixed(0.4, 0.4, 0.2))
                .expect("ranked hits")
                .results
        };
        let expected = ranked(pool);
        assert_eq!(expected.len(), 5);
        assert!(
            expected
                .iter()
                .all(|hit| hit.score.is_some() && !hit.matched_by.is_empty()),
            "{expected:?}"
        );
        assert_eq!(ranked(restored), expected);
    }

    #[test]
    fn captured_pool_merge_keeps_identical_local_ids_from_distinct_backends() {
        let params: SearchParams =
            serde_json::from_value(serde_json::json!({"query":"beacon"})).expect("query");
        let id = rift_protocol::identity::SymbolAddress::new(
            &serde_json::from_value(serde_json::json!("rust")).expect("language"),
            &rift_protocol::identity::SymbolPath::declaration(
                vec!["fixture".into()],
                vec!["beacon".into()],
            ),
        )
        .expect("modeled logical identity")
        .as_str()
        .to_owned();
        let pools = [pool("local", 0, Some(&id)), pool("extra", 0, Some(&id))];
        let result = merge_candidate_pools(&params, &pools, RankingWeights::fixed(0.5, 0.5, 0.0))
            .expect("combined pools");
        assert_eq!(result.results.len(), 2);
    }

    /// The answer copies the hits it shows, not every hit that matches.
    #[test]
    fn a_merge_copies_the_shown_hits_alone() {
        let params: SearchParams =
            serde_json::from_value(serde_json::json!({"query":"beacon","max_results":1}))
                .expect("query");
        let pools = [pool("local", 0, None), pool("local", 20, None)];
        let asked = std::cell::Cell::new(0);
        let proceed = || {
            asked.set(asked.get() + 1);
            Ok::<(), rift_error::RiftError>(())
        };
        let rows = rift_server::SearchRows::Page;
        let weights = RankingWeights::fixed(0.5, 0.5, 0.0);
        let merged = super::merge_candidate_rows(&params, rows, &pools, weights, &proceed)
            .expect("the first page");
        assert_eq!((merged.results.len(), merged.pagination.total), (1, 2));
        assert_eq!(asked.get(), 4, "two hits read, one sort, one hit copied");
    }

    /// Two hits are asked about twice each, as they are read and as they are copied, and the
    /// sort once. Whichever of these is refused, the merge ends there with that refusal.
    #[test]
    fn a_merge_ends_at_the_first_step_that_may_not_proceed() {
        const STEPS: usize = 5;

        let params: SearchParams =
            serde_json::from_value(serde_json::json!({"query":"beacon"})).expect("query");
        let pools = [pool("local", 0, None), pool("local", 20, None)];
        let merged = |allowed: usize| {
            let asked = std::cell::Cell::new(0);
            let proceed = || {
                asked.set(asked.get() + 1);
                if asked.get() > allowed {
                    return rift_error::errors::server::read_cancelled().fail();
                }
                Ok(())
            };
            let rows = rift_server::SearchRows::Every;
            let weights = RankingWeights::fixed(0.5, 0.5, 0.0);
            let merged = super::merge_candidate_rows(&params, rows, &pools, weights, &proceed);
            (merged.map(|result| result.results.len()), asked.get())
        };
        for allowed in 0..STEPS {
            let (refused, asked) = merged(allowed);
            assert_eq!(
                refused.expect_err("a refused step").slug(),
                rift_error::errors::server::read_cancelled::SLUG
            );
            assert_eq!(asked, allowed + 1);
        }
        let (answered, asked) = merged(STEPS);
        assert_eq!((answered.expect("every step proceeds"), asked), (2, STEPS));
    }

    #[test]
    fn captured_pool_merge_keeps_raw_ranges_and_deduplicates_same_physical_fact() {
        let params: SearchParams =
            serde_json::from_value(serde_json::json!({"query":"beacon"})).expect("query");
        let first = pool("local", 0, None);
        let second = pool("local", 20, None);
        let pools = [first.clone(), first, second];
        let result = merge_candidate_pools(&params, &pools, RankingWeights::fixed(0.5, 0.5, 0.0))
            .expect("raw facts");
        assert_eq!(result.results.len(), 2);
        assert!(result.results.iter().all(|hit| matches!(&hit.hit, rift_protocol::read::SearchHitTarget::Symbol { symbol } if symbol.fqdn.is_none())));
    }

    #[test]
    fn captured_identity_keeps_the_same_structural_fact_across_excerpt_changes() {
        let original = pool("local", 20, None);
        let mut edited = original.clone();
        Arc::make_mut(&mut edited.inputs.precise[0].order[0].hit).source =
            Some("a different excerpt".to_owned());
        let identity = |pool: &SearchCandidatePool| {
            super::captured_identity(pool, &pool.inputs.precise[0].order[0].hit)
                .expect("structural key")
        };
        assert_eq!(identity(&original), identity(&edited));
        Arc::make_mut(&mut edited.inputs.precise[0].order[0].hit)
            .range
            .as_mut()
            .expect("range")
            .end += 1;
        assert_ne!(identity(&original), identity(&edited));
    }

    /// The byte bound belongs to the messages between projects and to retained rows: hits
    /// held in memory are merged whatever their size.
    #[test]
    fn hits_past_the_message_bound_are_merged() {
        let params: SearchParams =
            serde_json::from_value(serde_json::json!({"query":"beacon"})).expect("query");
        let mut pool = pool("local", 0, None);
        Arc::make_mut(&mut pool.inputs.precise[0].order[0].hit).source =
            Some("\u{0001}".repeat(CANDIDATE_BYTES_MAX / 6));
        let pools = [pool];
        assert!(crate::proxy::encode_bounded(&pools, CANDIDATE_BYTES_MAX).is_err());
        let result = merge_candidate_pools(&params, &pools, RankingWeights::fixed(0.5, 0.5, 0.0))
            .expect("hits in memory have no byte bound");
        assert_eq!(result.results.len(), 1);
        assert_eq!(
            result.results[0].source,
            pools[0].inputs.precise[0].order[0].hit.source
        );
    }

    #[test]
    fn candidate_identity_keeps_two_versions_and_registry_mirrors_in_one_publication() {
        let params: SearchParams =
            serde_json::from_value(serde_json::json!({"query":"beacon"})).expect("query");
        let id = "rift://symbol/rust/beacon#beacon";
        let candidate = |registry: &str, version: &str| {
            let mut selected = pool("global", 0, Some(id));
            selected.publication = Some(
                rift_protocol::context::PublicationEvidence::new("analyzer-v1", "corpus-v1")
                    .expect("publication"),
            );
            if let rift_protocol::read::SearchHitTarget::Symbol { symbol } =
                &mut Arc::make_mut(&mut selected.inputs.precise[0].order[0].hit).hit
            {
                symbol.registry =
                    Some(rift_protocol::identity::Registry::parse(registry).expect("registry"));
                symbol.origin = serde_json::from_value(serde_json::json!({"location":"dependency","source_kind":"authored","package":{"manager":"cargo","registry":registry,"name":"beacon","version":version}})).expect("selected release");
            }
            selected
        };
        let first = candidate("crates.io", "1.0.0");
        let second = candidate("crates.io", "2.0.0");
        let mirror = candidate("mirror.example", "1.0.0");
        let result = merge_candidate_pools(
            &params,
            &[first.clone(), first, second, mirror],
            RankingWeights::fixed(0.5, 0.5, 0.0),
        )
        .expect("distinct selections");
        assert_eq!(result.results.len(), 3);
    }

    #[test]
    fn empty_candidate_orders_still_require_publication_agreement() {
        let params: SearchParams =
            serde_json::from_value(serde_json::json!({"query":"beacon"})).expect("query");
        let mut first = pool("global", 0, None);
        first.inputs.precise.clear();
        first.publication = Some(
            rift_protocol::context::PublicationEvidence::new("analyzer-v1", "corpus-v1")
                .expect("publication"),
        );
        let mut second = first.clone();
        second.publication = Some(
            rift_protocol::context::PublicationEvidence::new("analyzer-v1", "corpus-v2")
                .expect("changed publication"),
        );
        assert!(
            merge_candidate_pools(
                &params,
                &[first.clone(), second],
                RankingWeights::fixed(0.5, 0.5, 0.0)
            )
            .is_err()
        );
        first.publication = None;
        assert!(
            merge_candidate_pools(&params, &[first], RankingWeights::fixed(0.5, 0.5, 0.0)).is_err()
        );
    }
}
