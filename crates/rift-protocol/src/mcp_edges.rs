//! The MCP request and result of an edge read: candidate-bound occurrences of each symbol.

mod answer;

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::context::ReadContext;
use crate::identity::{SourceAddress, SymbolAddress};
use crate::producer::FactProducer;
use crate::read::{
    EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, MAX_RESULTS_DEFAULT, PAGE_DEFAULT,
    Pagination, ReadWarning, TextRange, TraversalDirection,
};
use crate::revision::Revision;
use crate::symbol_read::SymbolFqdns;
use crate::symbol_read::{
    SYMBOL_FQDNS_MAX, SYMBOL_MAX_RESULTS, SymbolBinding, SymbolCandidatesParams,
};
use rift_error::RiftError;

pub use answer::{
    EdgeAt, EdgeDirections, EdgeItem, EdgePage, EdgeWarning, EdgesToolResult, SymbolEdges,
};

/// Optional projections of an edge read. An omitted member is `false`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [{"providers": true}]))]
pub struct EdgesInclude {
    /// Attaches the sorted providers that reported each edge.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub providers: bool,
}

/// One projection an `edges` call adds to each edge.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum EdgeProjection {
    /// The tool that found each edge.
    Providers,
}

/// Reads every edge of one symbol, or of a list, in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.109"))]
#[schemars(extend("examples" = [
    {"symbol": "rift://symbol/typescript/app/parser#parse"},
    {"symbol": "rift://symbol/typescript/app/parser#parse", "direction": "out", "include": ["providers"], "context": "worktree=agent-a"}
]))]
pub struct EdgesParams {
    /// The worktree, commit or package release to read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("description" = crate::context::CONTEXT_DESCRIPTION))]
    pub context: Option<ReadContext>,
    /// One symbol address, or a list of up to 100.
    pub symbol: SymbolFqdns,
    /// `in` or `out`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<TraversalDirection>,
    /// One source of the symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceAddress>,
    /// `providers` adds the tool that found each edge.
    #[serde(
        default,
        deserialize_with = "crate::mcp_projection::deserialize_set",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    #[schemars(schema_with = "crate::mcp_projection::optional_set_schema::<EdgeProjection>")]
    pub include: BTreeSet<EdgeProjection>,
    /// Page of the answer. Starts at 1.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Entries per page.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = SYMBOL_MAX_RESULTS))]
    pub max_results: u64,
}

impl EdgesParams {
    /// The edge read this call selects: the namespace of its context, and the release of
    /// its package or `commit`, the commit its `revision` names, resolved by the caller.
    ///
    /// # Errors
    /// Returns the refusal of [`crate::identity::candidate_context`].
    pub fn request(&self, commit: Option<Revision>) -> Result<EdgesRequest, RiftError> {
        let (context, release) = crate::identity::candidate_context(self.context.as_ref())?;
        let revision = release.or(commit);
        let include = (!self.include.is_empty()).then(|| EdgesInclude {
            providers: self.include.contains(&EdgeProjection::Providers),
        });
        Ok(EdgesRequest {
            context,
            fqdn: self.symbol.clone(),
            revision,
            source: self.source.clone(),
            binding: None,
            direction: self.direction,
            include,
            page: self.page,
            edge_cursor: None,
            max_results: self.max_results,
        })
    }
}

/// Reads the edges of each selected candidate of one symbol address, or of a list, at one
/// namespace and revision: the request of the global API and of a resolved `edges` call.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "EdgesParams")]
#[schemars(extend("rift:since" = "v0.0.109"))]
#[schemars(extend("examples" = [
    {"fqdn": "rift://symbol/typescript/app/parser#parse"},
    {"fqdn": "rift://symbol/typescript/app/parser#parse", "direction": "out", "include": {"providers": true}}
]))]
pub struct EdgesRequest {
    /// Source owner selected for this read. Omitted selects the served project.
    #[serde(
        default,
        deserialize_with = "crate::identity::deserialize_mcp_context",
        skip_serializing_if = "crate::identity::SymbolNamespace::is_local"
    )]
    #[schemars(with = "crate::identity::SymbolNamespace<crate::identity::KnownRegistry>")]
    #[schemars(extend("default" = {"kind": "local"}))]
    pub context: crate::identity::SymbolNamespace,
    /// Public symbol address, or a bounded list of distinct addresses.
    pub fqdn: SymbolFqdns,
    /// State of the selected workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    /// Selects contributions before candidate grouping. Outgoing edges start at a selected
    /// contribution; incoming edges reach one through their `target_source`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceAddress>,
    /// Complete resolver binding of one candidate. Partial bindings do not match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<SymbolBinding>,
    /// `in` or `out` reads one direction. Omitted reads both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<TraversalDirection>,
    /// Projections attached to each edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<EdgesInclude>,
    /// One-based candidate page after selection.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Opaque continuation of one requested symbol's entries on the selected candidate page.
    /// The caller **MUST** continue that symbol with the same selection, direction and `max_results`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_cursor: Option<String>,
    /// Candidates and edge entries per page, at most 10,000. A physical occurrence
    /// with several claims stays together and can exceed the entry limit.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = SYMBOL_MAX_RESULTS))]
    pub max_results: u64,
}

fn default_page() -> u64 {
    PAGE_DEFAULT
}
fn default_max_results() -> u64 {
    MAX_RESULTS_DEFAULT
}

impl EdgesRequest {
    /// The candidate selection of one address, shared with `symbols`.
    #[must_use]
    pub fn candidate(&self, fqdn: &SymbolAddress) -> SymbolCandidatesParams {
        SymbolCandidatesParams {
            fqdn: fqdn.clone(),
            revision: self.revision.clone(),
            source: self.source.clone(),
            binding: self.binding.clone(),
            include: BTreeSet::new(),
            page: self.page,
            max_results: self.max_results,
        }
    }

    /// The directions this request reads, `in` before `out`.
    #[must_use]
    pub fn directions(&self) -> Vec<TraversalDirection> {
        self.direction.map_or_else(
            || vec![TraversalDirection::In, TraversalDirection::Out],
            |direction| vec![direction],
        )
    }
}

/// Exact target coordinates and resolver facts the provider established for one occurrence.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeTargetBinding {
    /// Resolver facts of the target candidate, when its address alone does not select it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facts: Option<SymbolBinding>,
    /// Byte offsets of the callable scope or local declaration inside `target_source`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<TextRange>,
    /// Address of a callable scope outside `target_source`, such as a generated scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceAddress>,
}

/// One physical occurrence of an edge.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeEntry {
    /// Byte range of the occurrence in the file of `from`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<TextRange>,
    /// Address of an occurrence outside the file of `from`, such as a fileless origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceAddress>,
    /// One-based line where the occurrence is written, in the file that holds
    /// it: the line of `range`, or where `from` begins when there is no range. Absent when the
    /// file is not served.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64))]
    pub line: Option<u64>,
    /// How the provider established this occurrence.
    pub derivation: EdgeDerivation,
    /// Likelihood of a `heuristic` occurrence, from 0 to 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 1))]
    pub confidence: Option<f64>,
    /// The established target contribution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_source: Option<SourceAddress>,
    /// Target resolver facts and exact scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_binding: Option<EdgeTargetBinding>,
    /// External producer name and revision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<FactProducer>,
}

/// Occurrences of one source contribution reaching one target candidate under one exact kind.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateEdge {
    /// The source contribution that owns the occurrences.
    pub from: SourceAddress,
    /// The owner's symbol address, on incoming edges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_symbol: Option<SymbolAddress>,
    /// The owner's `binding` selector, when its address alone does not select it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_binding: Option<SymbolBinding>,
    /// The target symbol address.
    pub to: SymbolAddress,
    /// Providers that reported these occurrences, with `include.providers`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub providers: BTreeSet<EdgeProvider>,
    /// The relation in the provider's vocabulary.
    pub kind: ExactKind,
    /// Portable relations. Empty keeps an unmapped exact kind.
    pub kinds: Vec<EdgeKind>,
    /// Physical occurrences in source order.
    #[schemars(length(min = 1))]
    pub entries: Vec<EdgeEntry>,
}

/// One selected candidate and its edges.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateEdges {
    /// Complete resolver facts when the source addresses alone do not select this candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<SymbolBinding>,
    /// Selected contributions of the candidate.
    pub sources: Vec<SourceAddress>,
    /// This page of edges in the selected directions. Empty adjacency keeps its candidate.
    pub edges: Vec<CandidateEdge>,
}

/// Candidate edges of one requested symbol address.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolEdgesResult {
    /// Requested public symbol address.
    pub fqdn: SymbolAddress,
    /// Independent candidates in deterministic order.
    #[schemars(length(max = SYMBOL_MAX_RESULTS))]
    pub candidates: Vec<CandidateEdges>,
    /// Candidate page and total after source and binding selection.
    pub pagination: Pagination,
    /// Opaque continuation of edge entries within this candidate page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// The served symbols whose addresses come closest to a requested address that does not
    /// exist, nearest first. Empty when the address has a candidate or names a library Rift
    /// does not read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = crate::symbol_read::SYMBOL_CLOSEST_MAX))]
    pub closest: Vec<SymbolAddress>,
    /// The standard library of an address without a candidate, when Rift does not read that
    /// library; the `edges` tool serves it.
    #[serde(skip)]
    pub library: Option<crate::symbol_read::SymbolLibrary>,
    /// The file or folder an address without a candidate points into, when Rift cannot open
    /// it; the `edges` tool serves it.
    #[serde(skip)]
    pub unreadable: Option<crate::symbol_read::UnreadablePlace>,
}

impl SymbolEdgesResult {
    /// The requested public symbol address.
    #[must_use]
    pub const fn fqdn(&self) -> &SymbolAddress {
        &self.fqdn
    }

    /// Checks the selected address, binding, sources and exact candidate page, and that every
    /// edge leaves a selected contribution or reaches the address in a requested direction.
    #[must_use]
    pub fn is_valid_for_request(
        &self,
        request: &SymbolCandidatesParams,
        directions: &[TraversalDirection],
    ) -> bool {
        let Self {
            fqdn,
            candidates,
            pagination,
            next_cursor,
            closest,
            library: _,
            unreadable: _,
        } = self;
        (closest.is_empty() || candidates.is_empty())
            && closest.len() <= crate::symbol_read::SYMBOL_CLOSEST_MAX
            && next_cursor.as_ref().is_none_or(|cursor| !cursor.is_empty())
            && fqdn == &request.fqdn
            && request.accepts_page(pagination, candidates.len())
            && candidates.iter().all(|candidate| {
                request.binding.as_ref().is_none_or(|binding| {
                    candidate
                        .binding
                        .as_ref()
                        .unwrap_or(&SymbolBinding::default())
                        == binding
                }) && !candidate.sources.is_empty()
                    && candidate
                        .sources
                        .iter()
                        .all(|source| request.accepts_retained_source(source))
                    && candidate.edges.iter().all(|edge| {
                        edge.kind.is_valid()
                            && !edge.entries.is_empty()
                            && directions
                                .iter()
                                .any(|direction| candidate.holds(edge, *direction, &request.fqdn))
                    })
            })
    }
}

impl CandidateEdges {
    /// Whether `edge` leaves one of this candidate's sources (outgoing), or reaches the
    /// candidate at `fqdn` (incoming). Each incoming entry names this candidate's target
    /// evidence, or is a competing claim at a use another entry of this answer reaches the
    /// candidate at.
    fn holds(
        &self,
        edge: &CandidateEdge,
        direction: TraversalDirection,
        fqdn: &SymbolAddress,
    ) -> bool {
        match direction {
            TraversalDirection::Out => self
                .sources
                .iter()
                .any(|source| SymbolCandidatesParams::accepts_selected_source(source, &edge.from)),
            TraversalDirection::In => {
                edge.from_symbol.is_some()
                    && edge.entries.iter().all(|entry| {
                        (&edge.to == fqdn && self.targets(entry))
                            || self.disputes(&edge.from, entry, fqdn)
                    })
            }
        }
    }

    /// Whether `entry` names this candidate's target evidence: one of its sources, or only
    /// resolver facts of its binding.
    fn targets(&self, entry: &EdgeEntry) -> bool {
        let facts = entry
            .target_binding
            .as_ref()
            .and_then(|binding| binding.facts.as_ref());
        match (&entry.target_source, facts) {
            (Some(target), _) => self
                .sources
                .iter()
                .any(|source| SymbolCandidatesParams::accepts_selected_source(source, target)),
            (None, Some(facts)) => self.binding.as_ref() == Some(facts),
            (None, None) => true,
        }
    }

    /// Whether another incoming entry from the same file reaches this candidate at the use of
    /// `entry`.
    fn disputes(&self, from: &SourceAddress, entry: &EdgeEntry, fqdn: &SymbolAddress) -> bool {
        self.edges
            .iter()
            .filter(|edge| {
                &edge.to == fqdn
                    && edge.from_symbol.is_some()
                    && edge.from.without_range() == from.without_range()
            })
            .flat_map(|edge| &edge.entries)
            .any(|other| {
                other.range == entry.range && other.source == entry.source && self.targets(other)
            })
    }
}

/// Candidate edges in the same order as the requested addresses.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [
    {"revision":"aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":"rift://symbol/typescript/app/parser#parse","candidates":[{"sources":["rift://source?namespace=local&path=parser.ts#0-48"],"edges":[{"from":"rift://source?namespace=local&path=parser.ts#0-48","to":"rift://symbol/typescript/app/lexer#next","kind":"calls","kinds":["calls"],"entries":[{"range":{"start":30,"end":36},"derivation":"resolution","target_source":"rift://source?namespace=local&path=lexer.ts#0-31"}]}]}],"pagination":{"page":1,"pages":1,"max_results":10,"total":1}}]},
]))]
pub struct EdgesResult {
    /// What the answer read, as its context line names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<crate::context::AnswerContext>,
    /// Publication shared by every candidate in this result.
    pub revision: Revision,
    /// Candidate edges for each requested address.
    #[schemars(length(min = 1, max = SYMBOL_FQDNS_MAX))]
    pub symbols: Vec<SymbolEdgesResult>,
    /// Read conditions recorded in the server log.
    #[serde(skip)]
    pub warnings: Vec<ReadWarning>,
    /// What kept standard library targets without a source; the `edges` tool serves it.
    #[serde(skip)]
    pub library: Vec<EdgeWarning>,
}

impl EdgesResult {
    /// Checks that every result answers its requested public address.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &EdgesRequest) -> bool {
        self.symbols.len() == request.fqdn.as_slice().len()
            && self
                .symbols
                .iter()
                .zip(&request.fqdn)
                .all(|(answer, fqdn)| {
                    answer.is_valid_for_request(&request.candidate(fqdn), &request.directions())
                })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "rift://symbol/typescript/app/parser#parse";

    #[test]
    fn candidates_carry_occurrence_entries_and_empty_selections()
    -> Result<(), Box<dyn std::error::Error>> {
        let request: EdgesRequest = serde_json::from_value(json!({
            "fqdn": [ID, "rift://symbol/typescript/app#main"],
            "direction": "out",
            "include": {"providers": true}
        }))?;
        let answer: EdgesResult = serde_json::from_value(json!({
            "revision": "aaaaaaaaaaaaaaaa.1",
            "symbols": [
                {"fqdn": ID, "candidates": [{
                    "sources": ["rift://source?namespace=local&path=parser.ts#0-48"],
                    "edges": [{
                        "from": "rift://source?namespace=local&path=parser.ts#0-48",
                        "to": "rift://symbol/typescript/app/lexer#next",
                        "providers": ["static"],
                        "kind": "calls",
                        "kinds": ["calls"],
                        "entries": [{"range": {"start": 30, "end": 36}, "derivation": "resolution"}]
                    }]
                }], "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 1}},
                {"fqdn": "rift://symbol/typescript/app#main", "candidates": [], "pagination": {"page": 1, "pages": 0, "max_results": 10, "total": 0}}
            ]
        }))?;
        assert!(answer.is_valid_for_request(&request));
        let mut invalid_cursor = answer.clone();
        invalid_cursor.symbols[0].next_cursor = Some(String::new());
        assert!(!invalid_cursor.is_valid_for_request(&request));
        let schema = serde_json::to_value(schemars::schema_for!(EdgesRequest))?;
        let validator = jsonschema::validator_for(&schema)?;
        assert!(validator.is_valid(&json!({"fqdn": ID})));
        assert!(!validator.is_valid(&json!({"fqdn": ID, "include": ["edges"]})));
        assert!(!validator.is_valid(&json!({"fqdn": ID, "direction": "incoming"})));
        let empty: SymbolEdgesResult = serde_json::from_value(json!({
            "fqdn": ID,
            "candidates": [{"sources": ["rift://source?namespace=local&path=parser.ts#0-48"], "edges": [{
                "from": "rift://source?namespace=local&path=parser.ts#0-48",
                "to": ID, "kind": "calls", "kinds": ["calls"], "entries": []
            }]}],
            "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 1}
        }))?;
        assert!(!empty.is_valid_for_request(
            &request.candidate(&request.fqdn.as_slice()[0]),
            &request.directions()
        ));
        Ok(())
    }

    #[test]
    fn validation_matches_selected_sources_page_and_direction()
    -> Result<(), Box<dyn std::error::Error>> {
        let answer = |edge: serde_json::Value, total: u64| {
            serde_json::from_value::<SymbolEdgesResult>(json!({
                "fqdn": ID,
                "candidates": [{
                    "sources": ["rift://source?namespace=local&path=parser.ts#0-48"],
                    "edges": [edge]
                }],
                "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": total}
            }))
        };
        let outgoing = json!({
            "from": "rift://source?namespace=local&path=parser.ts#0-48",
            "to": "rift://symbol/typescript/app/lexer#next",
            "kind": "calls", "kinds": ["calls"],
            "entries": [{"range": {"start": 30, "end": 36}, "derivation": "resolution"}]
        });
        let request: EdgesRequest =
            serde_json::from_value(json!({"fqdn": ID, "direction": "out"}))?;
        let candidate = request.candidate(&request.fqdn.as_slice()[0]);
        let out = [TraversalDirection::Out];
        let incoming = [TraversalDirection::In];
        assert!(answer(outgoing.clone(), 1)?.is_valid_for_request(&candidate, &out));
        assert!(!answer(outgoing.clone(), 1)?.is_valid_for_request(&candidate, &incoming));
        assert!(!answer(outgoing.clone(), 2)?.is_valid_for_request(&candidate, &out));
        let empty_page: SymbolEdgesResult = serde_json::from_value(json!({
            "fqdn": ID, "candidates": [],
            "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 1}
        }))?;
        assert!(!empty_page.is_valid_for_request(&candidate, &out));
        let other_file: EdgesRequest = serde_json::from_value(json!({
            "fqdn": ID, "source": "rift://source?namespace=local&path=other.ts"
        }))?;
        let other_file = other_file.candidate(&other_file.fqdn.as_slice()[0]);
        assert!(!answer(outgoing, 1)?.is_valid_for_request(&other_file, &out));
        let reaching = json!({
            "from": "rift://source?namespace=local&path=main.ts#0-20",
            "from_symbol": "rift://symbol/typescript/app#main",
            "to": ID,
            "kind": "calls", "kinds": ["calls"],
            "entries": [{"range": {"start": 5, "end": 10}, "derivation": "resolution"}]
        });
        assert!(answer(reaching.clone(), 1)?.is_valid_for_request(&candidate, &incoming));
        assert!(!answer(reaching, 1)?.is_valid_for_request(&candidate, &out));
        Ok(())
    }

    #[test]
    fn incoming_entries_name_the_selected_target_or_dispute_its_use()
    -> Result<(), Box<dyn std::error::Error>> {
        let reaching = |target: &str, facts: Option<serde_json::Value>| {
            let mut entry = json!({
                "range": {"start": 5, "end": 10}, "derivation": "resolution",
                "target_source": target
            });
            if let Some(facts) = facts {
                entry["target_binding"] = json!({"facts": facts});
            }
            json!({
                "from": "rift://source?namespace=local&path=main.ts#0-20",
                "from_symbol": "rift://symbol/typescript/app#main",
                "to": ID,
                "kind": "calls", "kinds": ["calls"],
                "entries": [entry]
            })
        };
        let answer = |edges: Vec<serde_json::Value>| {
            serde_json::from_value::<SymbolEdgesResult>(json!({
                "fqdn": ID,
                "candidates": [{
                    "sources": ["rift://source?namespace=local&path=parser.ts#0-48"],
                    "edges": edges
                }],
                "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 1}
            }))
        };
        let request: EdgesRequest = serde_json::from_value(json!({"fqdn": ID, "direction": "in"}))?;
        let candidate = request.candidate(&request.fqdn.as_slice()[0]);
        let incoming = [TraversalDirection::In];
        let selected = reaching("rift://source?namespace=local&path=parser.ts#0-48", None);
        let other = reaching("rift://source?namespace=local&path=other.ts#0-48", None);
        assert!(answer(vec![selected.clone()])?.is_valid_for_request(&candidate, &incoming));
        assert!(!answer(vec![other.clone()])?.is_valid_for_request(&candidate, &incoming));
        assert!(answer(vec![selected, other])?.is_valid_for_request(&candidate, &incoming));
        let mut binding_only = reaching("", Some(json!({"module": "other"})));
        binding_only["entries"][0]
            .as_object_mut()
            .ok_or("entry")?
            .remove("target_source");
        assert!(!answer(vec![binding_only])?.is_valid_for_request(&candidate, &incoming));
        Ok(())
    }

    #[test]
    fn tool_arguments_take_symbol_context_direction_and_pages()
    -> Result<(), Box<dyn std::error::Error>> {
        let plain: EdgesParams = serde_json::from_value(json!({"symbol": ID}))?;
        assert_eq!((plain.page, plain.max_results), (1, 10));
        let read = plain.request(None)?;
        assert!(read.context.is_local() && read.revision.is_none() && read.include.is_none());
        let selected: EdgesParams = serde_json::from_value(json!({
            "symbol": [ID], "context": "worktree=agent-a&revision=feat%2312",
            "direction": "in", "include": ["providers"], "page": 3, "max_results": 4
        }))?;
        let commit = Revision::commit(&"b".repeat(40))?;
        let read = selected.request(Some(commit.clone()))?;
        assert_eq!(read.revision, Some(commit));
        assert_eq!(read.include, Some(EdgesInclude { providers: true }));
        assert_eq!(read.directions(), vec![TraversalDirection::In]);
        assert_eq!(
            (read.page, read.max_results, read.edge_cursor),
            (3, 4, None)
        );
        let schema = serde_json::to_value(schemars::schema_for!(EdgesParams))?;
        let validator = jsonschema::validator_for(&schema)?;
        assert!(validator.is_valid(&json!({"symbol": ID, "context": "worktree=."})));
        assert!(!validator.is_valid(&json!({"symbol": ID, "include": ["edges"]})));
        Ok(())
    }
}
