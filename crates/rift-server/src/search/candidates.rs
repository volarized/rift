use rift_error::{RiftError, errors};
use rift_protocol::read::{
    ReadWarning, ResultOrder, SearchHit, SearchParams, SearchParamsTarget, SearchScope,
};
use rift_ranking::{
    ParsedQuery, QueryPhase, RankedCandidates, RankedIdentity, RankingInput, RankingInputKind,
};

use super::{
    BodyMatching, CandidateScreen, HitPayloads, IdentifierSources, ReadService, Resolution,
    SearchCriteria, SearchDocumentation, SelectedPaths, StoreAnswer, accepted_query,
    identifier_input, parsed_query, populate_symbol_lines, resolve_candidate, search_page_limit,
};
use crate::engine_read::EngineReferences;
use crate::file_lines::FileLines;

/// One projected candidate and its original ranking evidence.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchCandidateItem {
    /// Index-local identity, fields, file row and identifier comparison.
    pub ranked: RankedIdentity,
    /// Readable facts from the same captured index.
    pub hit: SearchHit,
}

/// One input order before combined ranking.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchCandidateInput {
    /// The index that produced this order.
    pub kind: RankingInputKind,
    /// Candidates in the original input order.
    pub order: Vec<SearchCandidateItem>,
}

/// Projected input orders from one immutable publication, before fusion or pagination.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchCandidateInputs {
    /// Exact query input orders.
    pub precise: Vec<SearchCandidateInput>,
    /// Widened query input orders.
    pub broad: Vec<SearchCandidateInput>,
    /// Orders of rows only retained revisions hold. They rank after both current phases.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<SearchCandidateInput>,
    /// Warnings recorded by this publication.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<ReadWarning>,
}

/// The files one search selects and the names it matches in them, before any of its matches
/// becomes a hit.
pub struct SearchCandidateMatches {
    query: ParsedQuery,
    selected: SelectedPaths,
    names: RankingInput,
}

impl SearchCandidateMatches {
    /// How many names match.
    #[must_use]
    pub fn names(&self) -> usize {
        self.names.order().len()
    }
}

impl ReadService {
    /// Collects lexical candidate inputs without combining or paging them.
    ///
    /// Every input retains the request's path and target filters. The caller binds
    /// these inputs to this publication before final ranking.
    ///
    /// # Errors
    ///
    /// Returns the existing search refusal or rejects selectors that require their own
    /// comparison, pattern or traversal operation.
    pub fn search_candidate_inputs(
        &self,
        params: &SearchParams,
        store: &StoreAnswer,
        references: &EngineReferences,
    ) -> Result<SearchCandidateInputs, RiftError> {
        let matches = self.search_candidate_matches(params, store, references)?;
        self.selected_candidate_inputs(params, store, references, matches, &|| false)
            .map(|(inputs, _sources)| inputs)
    }

    /// Selects the files of one search and matches its names in them, the first step of
    /// [`Self::search_candidate_view_input`].
    ///
    /// # Errors
    /// Returns the existing search or source selection refusal.
    pub fn search_candidate_matches(
        &self,
        params: &SearchParams,
        store: &StoreAnswer,
        references: &EngineReferences,
    ) -> Result<SearchCandidateMatches, RiftError> {
        let query = self.candidate_query(params, store, references)?;
        let selected = self.selected_paths(params.paths.as_ref())?;
        let index = self.index();
        let names = identifier_input(
            index,
            selected.matcher.as_ref(),
            index.root(),
            &query,
            identifier_sources(params, &selected),
        )?;
        Ok(SearchCandidateMatches {
            query,
            selected,
            names,
        })
    }

    /// Captures candidate inputs and original source from one bounded file selection, the one
    /// `matches` holds. `stopped` is asked before each candidate is screened and before each
    /// becomes a hit.
    ///
    /// # Errors
    /// Returns the existing search, source selection or captured material refusal, or
    /// `read_cancelled` once `stopped` answers true.
    pub fn search_candidate_view_input(
        &self,
        params: &SearchParams,
        store: &StoreAnswer,
        references: &EngineReferences,
        matches: SearchCandidateMatches,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(SearchCandidateInputs, crate::LocalSymbolViewInput), RiftError> {
        let (inputs, sources) =
            self.selected_candidate_inputs(params, store, references, matches, stopped)?;
        let material = self.local_search_view_input()?;
        let material = match sources {
            Some(sources) if params.scope != SearchScope::Global => {
                material.with_sources(&sources)?
            }
            _ => material,
        };
        Ok((inputs, material))
    }

    fn selected_candidate_inputs(
        &self,
        params: &SearchParams,
        store: &StoreAnswer,
        references: &EngineReferences,
        matches: SearchCandidateMatches,
        stopped: &dyn Fn() -> bool,
    ) -> Result<(SearchCandidateInputs, Option<rift_index::WorkspaceIndex>), RiftError> {
        let SearchCandidateMatches {
            query,
            selected,
            names,
        } = matches;
        let index = self.index();
        let resolution = Resolution {
            force_include: identifier_sources(params, &selected).force_include,
        };
        let documentation = matches!(
            params.target,
            SearchParamsTarget::Documentation | SearchParamsTarget::All
        )
        .then(|| SearchDocumentation::new(index, &params.scope, resolution));
        let body = BodyMatching::for_request(params.target, store, &query);
        let screen = CandidateScreen {
            index,
            matcher: selected.matcher.as_ref(),
            root: index.root(),
            target: params.target,
            resolution,
            documentation: documentation.as_ref(),
            history: store.history(),
            body: body.as_ref(),
            stopped,
        };
        let mut answer = SearchCandidateInputs {
            warnings: self.initial_search_warnings(&selected, params.target, references),
            ..SearchCandidateInputs::default()
        };
        if let Some(documentation) = &documentation {
            answer
                .warnings
                .extend(documentation.warnings().iter().cloned());
        }
        let mut precise = vec![names];
        precise.extend(store.precise().iter().cloned());
        let criteria = SearchCriteria {
            query: &query,
            target: params.target,
            payloads: HitPayloads::requested(params),
        };
        let mut lines = FileLines::default();
        answer.precise = projected_inputs(
            &screen,
            &precise,
            &query,
            QueryPhase::Precise,
            criteria,
            &mut answer.warnings,
            &mut lines,
        )?;
        answer.broad = projected_inputs(
            &screen,
            store.broad(),
            &query,
            QueryPhase::Broad,
            criteria,
            &mut answer.warnings,
            &mut lines,
        )?;
        answer.history = projected_inputs(
            &screen,
            &store.history_input().into_iter().collect::<Vec<_>>(),
            &query,
            QueryPhase::Precise,
            criteria,
            &mut answer.warnings,
            &mut lines,
        )?;
        if criteria.payloads.source {
            let page_end = usize::try_from(params.page)
                .unwrap_or(usize::MAX)
                .saturating_mul(search_page_limit(params)?);
            for input in &mut answer.history {
                history_sources(&mut input.order, screen.history, params.order, page_end)?;
            }
        }
        Ok((answer, selected.force_include))
    }

    fn candidate_query(
        &self,
        params: &SearchParams,
        store: &StoreAnswer,
        references: &EngineReferences,
    ) -> Result<ParsedQuery, RiftError> {
        self.accept_search_revision(params)?;
        self.validated_pattern(params, store, references)?;
        search_page_limit(params)?;
        if params.pattern.is_some()
            || params.change.is_some()
            || params.traversal.is_some()
            || params.target == SearchParamsTarget::Commit
        {
            return errors::server::read_unsupported()
                .capability("lexical candidate inputs for a non-lexical selector")
                .fail();
        }
        if (self.revision().is_some() || self.serves_staged())
            && super::force_include_requested(params)
        {
            return errors::server::read_unsupported()
                .capability("force_include at a revision")
                .fail();
        }
        let query = accepted_query(params)?.ok_or_else(|| {
            errors::server::read_invalid()
                .field("query")
                .violation("lexical candidate inputs require a query")
                .error()
        })?;
        parsed_query(query)
    }
}

/// The indexes `params` matches names in: the project's own, and the one over the files its
/// `force_include` selected.
fn identifier_sources<'a>(
    params: &SearchParams,
    selected: &'a SelectedPaths,
) -> IdentifierSources<'a> {
    let project = params.scope != SearchScope::Global;
    IdentifierSources {
        project,
        force_include: project.then_some(selected.force_include.as_ref()).flatten(),
    }
}

/// Gives the text of its declaration to each history candidate the requested page can
/// hold, and to no other. The reader of these inputs puts every current hit before every
/// history hit and keeps each input's own order, so a candidate takes a place on the page
/// only when fewer than `page_end` candidates before it in `order` can sort ahead of it.
fn history_sources(
    order: &mut [SearchCandidateItem],
    history: super::HistoryRows<'_>,
    sort: ResultOrder,
    page_end: usize,
) -> Result<(), RiftError> {
    for position in 0..order.len() {
        let ahead = match sort {
            ResultOrder::Relevance => position,
            ResultOrder::Path | ResultOrder::Identity => order[..position]
                .iter()
                .filter(|earlier| {
                    super::hit_ordering(&earlier.hit, &order[position].hit, sort).is_le()
                })
                .take(page_end)
                .count(),
        };
        if ahead >= page_end {
            continue;
        }
        let item = &mut order[position];
        if let Some(matched) = history.get(item.ranked.identity()) {
            item.hit.source = history.text(matched)?;
        }
    }
    Ok(())
}

fn projected_inputs(
    screen: &CandidateScreen<'_>,
    inputs: &[RankingInput],
    query: &ParsedQuery,
    phase: QueryPhase,
    criteria: SearchCriteria<'_>,
    warnings: &mut Vec<ReadWarning>,
    lines: &mut FileLines,
) -> Result<Vec<SearchCandidateInput>, RiftError> {
    let inputs = screen.projected(inputs, query, phase)?;
    let mut results = Vec::with_capacity(inputs.len());
    for input in inputs {
        let projected = RankedCandidates::input(&input, phase);
        let projected = screen.with_body_matches(projected);
        let mut ranked = Vec::with_capacity(projected.len());
        let mut hits = Vec::with_capacity(projected.len());
        for candidate in projected.candidates() {
            screen.proceed()?;
            let hit = if let Some(hit) = screen
                .documentation
                .and_then(|documentation| documentation.hit(candidate))
            {
                hit
            } else {
                match resolve_candidate(screen.index, screen.resolution, candidate.identity())? {
                    Some(resolved) => resolved.into_hit(criteria, candidate)?,
                    // A row only retained revisions hold answers as the symbol it declared.
                    None => match screen.history_hit(candidate)? {
                        Some(hit) => hit,
                        None => continue,
                    },
                }
            };
            ranked.push(candidate.ranked_identity());
            hits.push(SearchHit { score: None, ..hit });
        }
        // Once for all hits: each call records a span, and an input can hold thousands of hits.
        populate_symbol_lines(
            &mut hits,
            screen.index,
            screen.resolution.force_include,
            lines,
        )?;
        if criteria.payloads.source {
            warnings.extend(super::documentation::populate_sources(
                &mut hits,
                screen.index,
                screen.resolution,
            ));
        }
        let order = ranked
            .into_iter()
            .zip(hits)
            .map(|(ranked, hit)| SearchCandidateItem { ranked, hit })
            .collect();
        results.push(SearchCandidateInput {
            kind: input.kind(),
            order,
        });
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::{SearchCandidateInput, SearchCandidateInputs, SearchCandidateItem};
    use rift_protocol::read::{SearchHit, SearchHitTarget};
    use rift_ranking::{
        DocumentIdentity, FieldSet, RankedIdentity, RankingInputKind, SearchableField,
    };

    #[test]
    fn candidate_inputs_preserve_raw_physical_facts_without_a_canonical_id() {
        let hit: SearchHit = serde_json::from_value(serde_json::json!({
            "hit": {"target": "symbol", "symbol": {
                "language": "toml", "name": "lib", "kind": "table"
            }},
            "path": "Cargo.toml", "range": {"start": 0, "end": 4}
        }))
        .expect("a retained physical declaration");
        let ranked = RankedIdentity::new(
            DocumentIdentity::new("captured-provider-record").expect("a provider identity"),
            FieldSet::of(SearchableField::Name),
        );
        let input = SearchCandidateInputs {
            precise: vec![SearchCandidateInput {
                kind: RankingInputKind::Identifier,
                order: vec![SearchCandidateItem { ranked, hit }],
            }],
            ..SearchCandidateInputs::default()
        };
        let bytes = serde_json::to_vec(&input).expect("candidate inputs serialize");
        let decoded: SearchCandidateInputs =
            serde_json::from_slice(&bytes).expect("candidate inputs restore");
        let row = &decoded.precise[0].order[0];
        assert_eq!(row.ranked, input.precise[0].order[0].ranked);
        assert_eq!(row.hit, input.precise[0].order[0].hit);
        let SearchHitTarget::Symbol { symbol } = &row.hit.hit else {
            panic!("the physical symbol remains a symbol");
        };
        assert_eq!(symbol.fqdn, None);
    }

    #[test]
    fn candidate_input_decode_refuses_unknown_fields_and_invalid_document_identity() {
        let valid = serde_json::json!({
            "precise": [], "broad": [], "warnings": []
        });
        let mut unknown = valid.clone();
        unknown["unexpected"] = serde_json::json!(true);
        assert!(serde_json::from_value::<SearchCandidateInputs>(unknown).is_err());
        let mut invalid = valid;
        invalid["precise"] = serde_json::json!([{
            "kind": "identifier", "order": [{
                "ranked": {"identity": "", "fields": ["name"]},
                "hit": {"hit": {"target": "symbol", "symbol": {
                    "language": "toml", "name": "lib", "kind": "table"
                }}, "path": "Cargo.toml", "range": {"start": 0, "end": 4}}
            }]
        }]);
        assert!(serde_json::from_value::<SearchCandidateInputs>(invalid).is_err());
    }
}
