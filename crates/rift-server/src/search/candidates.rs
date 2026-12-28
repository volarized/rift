use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_error::{RiftError, errors};
use rift_protocol::read::{
    ReadWarning, ResultOrder, SearchHit, SearchParams, SearchParamsTarget, SearchScope,
};
use rift_ranking::{
    DocumentIdentity, ParsedQuery, QueryPhase, RankedCandidates, RankedIdentity, RankingInput,
    RankingInputKind,
};

use super::{
    BodyMatching, CandidateScreen, HitPayloads, IdentifierSources, ReadService, Resolution,
    SearchCriteria, SearchDocumentation, SelectedPaths, StoreAnswer, accepted_query,
    identifier_input, parsed_query, populate_symbol_lines, resolve_candidate, search_page_limit,
};
use crate::engine_read::EngineReferences;
use crate::file_lines::FileLines;

/// One projected candidate and its original ranking evidence.
#[derive(Clone, Debug)]
pub struct SearchCandidateItem {
    /// Index-local identity, fields, file row and identifier comparison.
    pub ranked: RankedIdentity,
    /// Readable facts from the same captured index. They are the same in every order that
    /// ranks the candidate: the fields that matched and the score belong to the combined
    /// ranking, which sets them. Orders that were read back share it.
    pub hit: Arc<SearchHit>,
}

/// One input order before combined ranking.
#[derive(Clone, Debug)]
pub struct SearchCandidateInput {
    /// The index that produced this order.
    pub kind: RankingInputKind,
    /// Candidates in the original input order.
    pub order: Vec<SearchCandidateItem>,
}

/// Projected input orders from one immutable publication, before fusion or pagination.
///
/// Several orders rank the same hit. The encoded form writes it once, and each order names it
/// by its place. No order names a place twice, and no phase has more orders than there are
/// ranking inputs.
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(try_from = "EncodedInputs")]
pub struct SearchCandidateInputs {
    /// Exact query input orders.
    pub precise: Vec<SearchCandidateInput>,
    /// Widened query input orders.
    pub broad: Vec<SearchCandidateInput>,
    /// Orders of rows only retained revisions hold. They rank after both current phases.
    pub history: Vec<SearchCandidateInput>,
    /// Warnings recorded by this publication.
    pub warnings: Vec<ReadWarning>,
}

/// [`SearchCandidateInputs`] with each distinct hit once.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodedInputs<Hit = SearchHit, Ranked = RankedIdentity, Warnings = Vec<ReadWarning>> {
    hits: Vec<Hit>,
    precise: Vec<EncodedInput<Ranked>>,
    broad: Vec<EncodedInput<Ranked>>,
    history: Vec<EncodedInput<Ranked>>,
    warnings: Warnings,
}

/// One order, each candidate with the place of its hit in [`EncodedInputs::hits`].
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EncodedInput<Ranked> {
    kind: RankingInputKind,
    order: Vec<(Ranked, usize)>,
}

impl serde::Serialize for SearchCandidateInputs {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut hits = DistinctHits::default();
        let precise = hits.encoded(&self.precise);
        let broad = hits.encoded(&self.broad);
        let history = hits.encoded(&self.history);
        EncodedInputs {
            hits: hits.hits,
            precise,
            broad,
            history,
            warnings: &self.warnings,
        }
        .serialize(serializer)
    }
}

impl TryFrom<EncodedInputs> for SearchCandidateInputs {
    type Error = &'static str;

    fn try_from(encoded: EncodedInputs) -> Result<Self, Self::Error> {
        let hits: Vec<_> = encoded.hits.into_iter().map(Arc::new).collect();
        Ok(Self {
            precise: decoded(encoded.precise, &hits)?,
            broad: decoded(encoded.broad, &hits)?,
            history: decoded(encoded.history, &hits)?,
            warnings: encoded.warnings,
        })
    }
}

/// The orders of one phase, each candidate with the hit of `hits` that it names.
fn decoded(
    inputs: Vec<EncodedInput<RankedIdentity>>,
    hits: &[Arc<SearchHit>],
) -> Result<Vec<SearchCandidateInput>, &'static str> {
    if inputs.len() > RankingInputKind::ALL.len() {
        return Err("a phase has more orders than there are ranking inputs");
    }
    let mut decoded = Vec::with_capacity(inputs.len());
    for input in inputs {
        let mut named = BTreeSet::new();
        let mut order = Vec::with_capacity(input.order.len());
        for (ranked, place) in input.order {
            let hit = hits
                .get(place)
                .ok_or("a candidate names a hit that is not there")?;
            if !named.insert(place) {
                return Err("an order names a hit twice");
            }
            order.push(SearchCandidateItem {
                ranked,
                hit: Arc::clone(hit),
            });
        }
        decoded.push(SearchCandidateInput {
            kind: input.kind,
            order,
        });
    }
    Ok(decoded)
}

/// The distinct hits of the orders encoded so far.
#[derive(Default)]
struct DistinctHits<'inputs> {
    hits: Vec<&'inputs SearchHit>,
    places: BTreeMap<&'inputs DocumentIdentity, Vec<usize>>,
}

impl<'inputs> DistinctHits<'inputs> {
    fn encoded(
        &mut self,
        inputs: &'inputs [SearchCandidateInput],
    ) -> Vec<EncodedInput<&'inputs RankedIdentity>> {
        inputs
            .iter()
            .map(|input| {
                let mut named = BTreeSet::new();
                EncodedInput {
                    kind: input.kind,
                    order: input
                        .order
                        .iter()
                        .map(|item| (&item.ranked, self.place(item, &mut named)))
                        .collect(),
                }
            })
            .collect()
    }

    /// The place of the hit of `item`, which joins the places its order has `named`. One
    /// identity has several hits when an order gives it a text of its own. An order that ranks
    /// it twice, as one does for a part of `a` and a file called `a#1`, names two places.
    fn place(&mut self, item: &'inputs SearchCandidateItem, named: &mut BTreeSet<usize>) -> usize {
        let places = self.places.entry(item.ranked.identity()).or_default();
        let held = places
            .iter()
            .copied()
            .find(|place| !named.contains(place) && *self.hits[*place] == *item.hit);
        let place = held.unwrap_or(self.hits.len());
        if held.is_none() {
            self.hits.push(&item.hit);
            places.push(place);
        }
        named.insert(place);
        place
    }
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
            Arc::make_mut(&mut item.hit).source = history.text(matched)?;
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
            hits.push(SearchHit {
                matched_by: Vec::new(),
                score: None,
                ..hit
            });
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
            .map(|(ranked, hit)| SearchCandidateItem {
                ranked,
                hit: Arc::new(hit),
            })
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
    use std::collections::BTreeSet;
    use std::sync::Arc;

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
                order: vec![SearchCandidateItem {
                    ranked,
                    hit: Arc::new(hit),
                }],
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
            "hits": [], "precise": [], "broad": [], "history": [], "warnings": []
        });
        assert!(serde_json::from_value::<SearchCandidateInputs>(valid.clone()).is_ok());
        let mut unknown = valid.clone();
        unknown["unexpected"] = serde_json::json!(true);
        assert!(serde_json::from_value::<SearchCandidateInputs>(unknown).is_err());
        let mut named = serde_json::to_value(two_orders_of_one_hit()).expect("encoded inputs");
        assert!(serde_json::from_value::<SearchCandidateInputs>(named.clone()).is_ok());
        let mut invalid = named.clone();
        invalid["precise"][0]["order"][0][0]["identity"] = serde_json::json!("");
        assert!(serde_json::from_value::<SearchCandidateInputs>(invalid).is_err());
        named["precise"][0]["order"][0][1] = serde_json::json!(7);
        assert!(serde_json::from_value::<SearchCandidateInputs>(named).is_err());
    }

    /// A hit that a precise and a broad order rank, and a second text of it in the history.
    fn two_orders_of_one_hit() -> SearchCandidateInputs {
        let hit: SearchHit = serde_json::from_value(serde_json::json!({
            "hit": {"target": "symbol", "symbol": {
                "language": "toml", "name": "lib", "kind": "table"
            }},
            "path": "Cargo.toml", "range": {"start": 0, "end": 4}
        }))
        .expect("a retained physical declaration");
        let input = |kind, field, hit| SearchCandidateInput {
            kind,
            order: vec![SearchCandidateItem {
                ranked: RankedIdentity::new(
                    DocumentIdentity::new("record").expect("a provider identity"),
                    FieldSet::of(field),
                ),
                hit: Arc::new(hit),
            }],
        };
        let earlier = SearchHit {
            source: Some("[lib]".to_owned()),
            ..hit.clone()
        };
        let name = SearchableField::Name;
        SearchCandidateInputs {
            precise: vec![input(RankingInputKind::Identifier, name, hit.clone())],
            broad: vec![input(
                RankingInputKind::Lexical,
                SearchableField::FileContent,
                hit,
            )],
            history: vec![input(RankingInputKind::Lexical, name, earlier)],
            ..SearchCandidateInputs::default()
        }
    }

    #[test]
    fn a_hit_of_several_orders_is_encoded_once() {
        let inputs = two_orders_of_one_hit();
        let encoded = serde_json::to_value(&inputs).expect("encoded inputs");
        assert_eq!(encoded["hits"].as_array().map(Vec::len), Some(2));
        let decoded: SearchCandidateInputs =
            serde_json::from_value(encoded).expect("decoded inputs");
        for (held, restored) in [
            (&inputs.precise, &decoded.precise),
            (&inputs.broad, &decoded.broad),
            (&inputs.history, &decoded.history),
        ] {
            assert_eq!(held[0].kind, restored[0].kind);
            assert_eq!(held[0].order[0].ranked, restored[0].order[0].ranked);
            assert_eq!(held[0].order[0].hit, restored[0].order[0].hit);
        }
    }

    /// Every phase has an order of each ranking input, and each order ranks one row twice.
    #[test]
    fn a_message_with_every_order_is_read_back_whole() {
        let row = two_orders_of_one_hit().precise[0].order[0].clone();
        let item = |position: usize| SearchCandidateItem {
            ranked: RankedIdentity::new(
                DocumentIdentity::new(format!("record-{position}")).expect("a provider identity"),
                FieldSet::of(SearchableField::Name),
            ),
            hit: Arc::new(SearchHit {
                source: Some(format!("text {position}")),
                ..SearchHit::clone(&row.hit)
            }),
        };
        let phase = || {
            RankingInputKind::ALL
                .map(|kind| SearchCandidateInput {
                    kind,
                    order: vec![item(2), item(0), item(1), item(0)],
                })
                .to_vec()
        };
        let inputs = SearchCandidateInputs {
            precise: phase(),
            broad: phase(),
            history: phase(),
            ..SearchCandidateInputs::default()
        };
        let encoded = serde_json::to_value(&inputs).expect("encoded inputs");
        assert_eq!(encoded["hits"].as_array().map(Vec::len), Some(4));
        let decoded: SearchCandidateInputs =
            serde_json::from_value(encoded).expect("decoded inputs");
        let rows = |inputs: &SearchCandidateInputs| {
            [&inputs.precise, &inputs.broad, &inputs.history].map(|phase| {
                phase
                    .iter()
                    .flat_map(|input| input.order.iter().map(move |item| (input.kind, item)))
                    .map(|(kind, item)| (kind, item.ranked.clone(), Arc::clone(&item.hit)))
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(rows(&decoded), rows(&inputs));
        let shared: BTreeSet<_> = rows(&decoded)
            .iter()
            .flatten()
            .map(|(_, _, hit)| Arc::as_ptr(hit))
            .collect();
        assert_eq!(shared.len(), 4, "a hit is held once for all orders");
    }

    /// Why `message` is not read.
    fn refusal(message: serde_json::Value) -> String {
        serde_json::from_value::<SearchCandidateInputs>(message)
            .expect_err("the message is refused")
            .to_string()
    }

    #[test]
    fn an_order_that_names_a_hit_twice_is_refused() {
        let mut message = serde_json::to_value(two_orders_of_one_hit()).expect("encoded inputs");
        let row = message["broad"][0]["order"][0].clone();
        message["broad"][0]["order"] = serde_json::json!([row.clone(), row]);
        let refusal = refusal(message);
        assert!(refusal.contains("names a hit twice"), "{refusal}");
    }

    #[test]
    fn a_phase_with_more_orders_than_ranking_inputs_is_refused() {
        let message = serde_json::to_value(two_orders_of_one_hit()).expect("encoded inputs");
        for phase in ["precise", "broad", "history"] {
            let orders = |count| {
                let mut message = message.clone();
                message[phase] = vec![message[phase][0].clone(); count].into();
                message
            };
            let most = RankingInputKind::ALL.len();
            assert!(serde_json::from_value::<SearchCandidateInputs>(orders(most)).is_ok());
            let refusal = refusal(orders(most + 1));
            assert!(refusal.contains("more orders"), "{phase}: {refusal}");
        }
    }
}
