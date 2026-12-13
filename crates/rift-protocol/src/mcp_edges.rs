//! The MCP request and result of an edge read: candidate-bound occurrences of each symbol.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::{SourceAddress, SymbolAddress};
use crate::mcp_symbol::SymbolAddresses;
use crate::producer::FactProducer;
use crate::read::{
    EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, MAX_RESULTS_DEFAULT, PAGE_DEFAULT,
    Pagination, ReadWarning, TextRange, TraversalDirection,
};
use crate::revision::Revision;
use crate::symbol_read::{
    SYMBOL_FQDNS_MAX, SYMBOL_MAX_RESULTS, SymbolBinding, SymbolCandidatesParams,
    SymbolUnavailableReason,
};

/// Most edges one candidate lists.
pub const CANDIDATE_EDGES_MAX: usize = 10_000;

/// Optional projections of an edge read. An omitted member is `false`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgesInclude {
    /// Attaches the sorted providers that reported each edge.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub providers: bool,
}

/// Reads the edges of each selected candidate of one symbol address, or of a list.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.109"))]
#[schemars(extend("examples" = [
    {"fqdn": "rift://symbol/typescript/app/parser#parse"},
    {"fqdn": "rift://symbol/typescript/app/parser#parse", "direction": "out", "include": {"providers": true}}
]))]
pub struct EdgesParams {
    /// Public symbol address, or a bounded list of distinct addresses.
    pub fqdn: SymbolAddresses,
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
    #[serde(default, skip_serializing_if = "is_default")]
    pub include: EdgesInclude,
    /// One-based candidate page after selection.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Candidates per page, at most 10,000.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = SYMBOL_MAX_RESULTS))]
    pub max_results: u64,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes the field by reference"
)]
fn is_default(include: &EdgesInclude) -> bool {
    *include == EdgesInclude::default()
}
fn default_page() -> u64 {
    PAGE_DEFAULT
}
fn default_max_results() -> u64 {
    MAX_RESULTS_DEFAULT
}

impl EdgesParams {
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
    /// Edges of the selected directions. Empty adjacency keeps its candidate.
    #[schemars(length(max = CANDIDATE_EDGES_MAX))]
    pub edges: Vec<CandidateEdge>,
}

/// Candidate edges of one requested address, or a typed cause of unavailability.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum SymbolEdgesResult {
    /// The selection or its coverage could not be established.
    Unavailable {
        /// Requested public symbol address.
        fqdn: SymbolAddress,
        /// Typed selection, coverage or result-bound failure.
        reason: SymbolUnavailableReason,
    },
    /// The candidate selection is established.
    #[serde(untagged)]
    Candidates {
        /// Requested public symbol address.
        fqdn: SymbolAddress,
        /// Independent candidates in deterministic order.
        #[schemars(length(max = SYMBOL_MAX_RESULTS))]
        candidates: Vec<CandidateEdges>,
        /// Candidate page and total after source and binding selection.
        pagination: Pagination,
    },
}

impl SymbolEdgesResult {
    /// The answer for `request` when its read failed with `reason`.
    #[must_use]
    pub fn unavailable(request: &SymbolCandidatesParams, reason: SymbolUnavailableReason) -> Self {
        Self::Unavailable {
            fqdn: request.fqdn.clone(),
            reason,
        }
    }

    /// The requested public symbol address.
    #[must_use]
    pub const fn fqdn(&self) -> &SymbolAddress {
        match self {
            Self::Unavailable { fqdn, .. } | Self::Candidates { fqdn, .. } => fqdn,
        }
    }

    /// Checks the selected address, binding and candidate page.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &SymbolCandidatesParams) -> bool {
        match self {
            Self::Unavailable { fqdn, .. } => fqdn == &request.fqdn,
            Self::Candidates {
                fqdn,
                candidates,
                pagination,
            } => {
                fqdn == &request.fqdn
                    && pagination
                        == &Pagination::new(request.page, request.max_results, pagination.total)
                    && u64::try_from(candidates.len())
                        .is_ok_and(|count| count <= request.max_results)
                    && candidates.iter().all(|candidate| {
                        request.binding.as_ref().is_none_or(|binding| {
                            candidate
                                .binding
                                .as_ref()
                                .unwrap_or(&SymbolBinding::default())
                                == binding
                        }) && !candidate.sources.is_empty()
                            && candidate.edges.len() <= CANDIDATE_EDGES_MAX
                            && candidate
                                .edges
                                .iter()
                                .all(|edge| edge.kind.is_valid() && !edge.entries.is_empty())
                    })
            }
        }
    }
}

/// Candidate edges in the same order as the requested addresses.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [
    {"revision":"rift://revision/tree/aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":"rift://symbol/typescript/app/parser#parse","candidates":[{"sources":["rift://source?namespace=local&project=local&worktree=local&path=parser.ts#0-48"],"edges":[{"from":"rift://source?namespace=local&project=local&worktree=local&path=parser.ts#0-48","to":"rift://symbol/typescript/app/lexer#next","kind":"calls","kinds":["calls"],"entries":[{"range":{"start":30,"end":36},"derivation":"resolution","target_source":"rift://source?namespace=local&project=local&worktree=local&path=lexer.ts#0-31"}]}]}],"pagination":{"page":1,"pages":1,"max_results":10,"total":1}}],"complete":false},
    {"revision":"rift://revision/tree/aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":"rift://symbol/typescript/app/parser#parse","outcome":"unavailable","reason":"insufficient_coverage"}],"complete":false}
]))]
pub struct EdgesResult {
    /// Publication shared by every candidate in this result.
    pub revision: Revision,
    /// Candidate edges or a typed unavailable result for each requested address.
    #[schemars(length(min = 1, max = SYMBOL_FQDNS_MAX))]
    pub symbols: Vec<SymbolEdgesResult>,
    /// Whether analysis covered every relation kind and occurrence of the requested scope.
    /// Empty adjacency proves absence only when `complete` is `true`.
    pub complete: bool,
    /// Read conditions recorded in the server log.
    #[serde(skip)]
    pub warnings: Vec<ReadWarning>,
}

impl EdgesResult {
    /// Checks that every result answers its requested public address.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &EdgesParams) -> bool {
        self.symbols.len() == request.fqdn.as_slice().len()
            && self
                .symbols
                .iter()
                .zip(&request.fqdn)
                .all(|(answer, fqdn)| answer.is_valid_for_request(&request.candidate(fqdn)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "rift://symbol/typescript/app/parser#parse";

    #[test]
    fn candidates_carry_occurrence_entries_and_unavailable_reasons()
    -> Result<(), Box<dyn std::error::Error>> {
        let request: EdgesParams = serde_json::from_value(json!({
            "fqdn": [ID, "rift://symbol/typescript/app#main"],
            "direction": "out",
            "include": {"providers": true}
        }))?;
        let answer: EdgesResult = serde_json::from_value(json!({
            "revision": "rift://revision/tree/aaaaaaaaaaaaaaaa.1",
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
                {"fqdn": "rift://symbol/typescript/app#main", "outcome": "unavailable", "reason": "insufficient_coverage"}
            ],
            "complete": true
        }))?;
        assert!(answer.is_valid_for_request(&request));
        let schema = serde_json::to_value(schemars::schema_for!(EdgesParams))?;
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
        assert!(!empty.is_valid_for_request(&request.candidate(&request.fqdn.as_slice()[0])));
        Ok(())
    }
}
