//! The MCP request and result of a flow read: paths of call edges between a pair of symbols.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::{KnownRegistry, Registry, SymbolAddress};
use crate::read::{EdgeKind, ReadWarning};
use crate::revision::Revision;

/// Most flows one answer lists.
pub const FLOWS_MAX_RESULTS: u64 = 32;
/// Flows one answer lists when the request names no `max_results`.
pub const FLOWS_MAX_RESULTS_DEFAULT: u64 = 5;
/// Most steps one flow lists: the call hops a flow walk follows, plus its first symbol.
pub const FLOW_STEPS_MAX: u64 = 9;
/// Kind of the edges a flow walk follows: each step calls the next.
pub const FLOW_EDGE_KIND: EdgeKind = EdgeKind::Calls;

/// Reads the paths of call edges that lead from one symbol to another at a selected revision.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.109"))]
#[schemars(extend("examples" = [
    {"from": "rift://symbol/rust/app#main", "to": "rift://symbol/rust/app/parser#parse"}
]))]
pub struct FlowsToolParams {
    /// Source owner selected for this read. Omitted selects the served project.
    #[serde(default, deserialize_with = "crate::identity::deserialize_mcp_context")]
    #[schemars(with = "crate::identity::SymbolNamespace<crate::identity::KnownRegistry>")]
    pub context: crate::identity::SymbolNamespace,

    /// The symbol each flow starts at: the first caller.
    pub from: SymbolAddress,
    /// The symbol each flow ends at: the last callee. It belongs to the owner of `from`.
    pub to: SymbolAddress,
    /// Selects the defining registry of a package pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<KnownRegistry>,
    /// Selects a commit, release, or served tree. Omitted reads the current tree or the package
    /// version pinned by the workspace, when one is pinned. A moved tree revision is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    /// Flows to return, at most 32.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = FLOWS_MAX_RESULTS))]
    pub max_results: u64,
}

impl From<FlowsToolParams> for FlowsParams {
    fn from(params: FlowsToolParams) -> Self {
        Self {
            context: params.context,
            from: params.from,
            to: params.to,
            registry: params.registry.map(Registry::from),
            revision: params.revision,
            max_results: params.max_results,
        }
    }
}

// The global API request of a flow read: `registry` also names a configured registry
// endpoint, which the MCP `flows` tool (`FlowsToolParams`) does not accept.
/// Reads the paths of call edges that lead from one symbol to another at a selected revision.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.109"))]
#[schemars(extend("examples" = [
    {"from": "rift://symbol/rust/app#main", "to": "rift://symbol/rust/app/parser#parse"}
]))]
pub struct FlowsParams {
    /// Source owner selected for this read. Omitted selects the served project.
    #[serde(default)]
    pub context: crate::identity::SymbolNamespace,

    /// The symbol each flow starts at: the first caller.
    pub from: SymbolAddress,
    /// The symbol each flow ends at: the last callee. It belongs to the owner of `from`.
    pub to: SymbolAddress,
    /// Selects the defining registry of a package pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<Registry>,
    /// Selects a commit, release, or served tree. Omitted reads the current tree or the package
    /// version pinned by the workspace, when one is pinned. A moved tree revision is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    /// Flows to return, at most 32.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = FLOWS_MAX_RESULTS))]
    pub max_results: u64,
}

fn default_max_results() -> u64 {
    FLOWS_MAX_RESULTS_DEFAULT
}

/// One path of call edges from `from` to `to`.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Flow {
    /// The steps of the path in call order: `from` first, `to` last, each calling the next.
    #[schemars(length(min = 2, max = FLOW_STEPS_MAX))]
    pub steps: Vec<FlowStep>,
}

/// One step of a flow: a symbol, and the kind of the edge that reaches it from the step before.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlowStep {
    /// The symbol of this step.
    pub symbol: SymbolAddress,
    /// The kind of the edge from the step before to this one. Absent on the first step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<EdgeKind>,
}

/// The flows between a pair of symbols, shortest first.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [
    {
        "from": "rift://symbol/rust/app#main",
        "to": "rift://symbol/rust/app/parser#parse",
        "revision": "rift://revision/tree/4e1b6c1ab5d6ddbd.1764460800000123",
        "flows": [{"steps": [
            {"symbol": "rift://symbol/rust/app#main"},
            {"symbol": "rift://symbol/rust/app/config#load", "kind": "calls"},
            {"symbol": "rift://symbol/rust/app/parser#parse", "kind": "calls"}
        ]}]
    }
]))]
pub struct FlowsResult {
    /// The requested first caller.
    pub from: SymbolAddress,
    /// The requested last callee.
    pub to: SymbolAddress,
    /// The revision the flows were read at.
    pub revision: Revision,
    /// Distinct flows, shortest first, then in step order.
    #[schemars(length(max = FLOWS_MAX_RESULTS))]
    pub flows: Vec<Flow>,
    /// Read conditions sent to the server log.
    #[serde(skip)]
    pub warnings: Vec<ReadWarning>,
}

impl FlowsResult {
    /// Checks that an answer names the requested pair and only flows that join it.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &FlowsParams) -> bool {
        self.revision.answers_for(&request.context)
            && request.revision.as_ref().is_none_or(|revision| {
                revision == &self.revision
                    || matches!(
                        (revision.point(), self.revision.point()),
                        (
                            crate::revision::RevisionPoint::Reference(_),
                            crate::revision::RevisionPoint::Commit(_)
                        )
                    )
            })
            && self.from == request.from
            && self.to == request.to
            && u64::try_from(self.flows.len()).is_ok_and(|count| count <= request.max_results)
            && self.flows.iter().all(|flow| {
                flow.steps.first().map(|step| &step.symbol) == Some(&request.from)
                    && flow.steps.last().map(|step| &step.symbol) == Some(&request.to)
                    && flow
                        .steps
                        .iter()
                        .enumerate()
                        .all(|(index, step)| step.kind.is_some() == (index > 0))
                    && u64::try_from(flow.steps.len())
                        .is_ok_and(|steps| (2..=FLOW_STEPS_MAX).contains(&steps))
            })
            && self.flows.windows(2).all(|pair| {
                (pair[0].steps.len(), &pair[0].steps) < (pair[1].steps.len(), &pair[1].steps)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FROM: &str = "rift://symbol/rust/app#main";
    const TO: &str = "rift://symbol/rust/app/parser#parse";
    const TREE: &str = "rift://revision/tree/4e1b6c1ab5d6ddbd.1764460800000123";

    #[test]
    fn selected_context_and_revision_bind_the_flow_answer() -> Result<(), Box<dyn std::error::Error>>
    {
        let owner =
            crate::identity::SymbolNamespace::registry_package("cargo", "crates.io", "demo")?;
        let revision = crate::revision::Revision::release(&owner, "1.0.0")?;
        let mut request: FlowsParams = serde_json::from_value(json!({
            "from": FROM, "to": TO, "context": owner, "revision": revision
        }))?;
        let answer: FlowsResult = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": revision,
            "flows": [{"steps": [{"symbol":FROM},{"symbol":TO,"kind":"calls"}]}]
        }))?;
        assert!(answer.is_valid_for_request(&request));
        request.context =
            crate::identity::SymbolNamespace::registry_package("cargo", "crates.io", "other")?;
        assert!(!answer.is_valid_for_request(&request));
        assert_eq!(answer.from, request.from);
        assert_eq!(answer.to, request.to);
        Ok(())
    }

    #[test]
    fn reference_requests_accept_resolved_commits() -> Result<(), Box<dyn std::error::Error>> {
        let request: FlowsParams = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": "rift://revision/git/main"
        }))?;
        let mut answer: FlowsResult = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": format!("rift://revision/git/{}", "a".repeat(40)), "flows": []
        }))?;
        assert!(answer.is_valid_for_request(&request));
        answer.revision = Revision::parse(TREE)?;
        assert!(!answer.is_valid_for_request(&request));
        Ok(())
    }

    #[test]
    fn flows_join_the_requested_pair_shortest_first() -> Result<(), Box<dyn std::error::Error>> {
        let request: FlowsParams = serde_json::from_value(json!({"from": FROM, "to": TO}))?;
        assert_eq!(request.max_results, FLOWS_MAX_RESULTS_DEFAULT);
        let middle = "rift://symbol/rust/app/config#load";
        let answer: FlowsResult = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": TREE,
            "flows": [
                {"steps": [{"symbol": FROM}, {"symbol": TO, "kind": "calls"}]},
                {"steps": [
                    {"symbol": FROM},
                    {"symbol": middle, "kind": "calls"},
                    {"symbol": TO, "kind": "calls"}
                ]}
            ]
        }))?;
        assert!(answer.is_valid_for_request(&request));
        let unlabeled: FlowsResult = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": TREE,
            "flows": [{"steps": [{"symbol": FROM}, {"symbol": TO}]}]
        }))?;
        assert!(!unlabeled.is_valid_for_request(&request));
        let reversed: FlowsResult = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": TREE,
            "flows": [
                {"steps": [
                    {"symbol": FROM},
                    {"symbol": middle, "kind": "calls"},
                    {"symbol": TO, "kind": "calls"}
                ]},
                {"steps": [{"symbol": FROM}, {"symbol": TO, "kind": "calls"}]}
            ]
        }))?;
        assert!(!reversed.is_valid_for_request(&request));
        let schema = serde_json::to_value(schemars::schema_for!(FlowsParams))?;
        let validator = jsonschema::validator_for(&schema)?;
        assert!(validator.is_valid(&json!({"from": FROM, "to": TO, "max_results": 32})));
        assert!(!validator.is_valid(&json!({"from": FROM, "to": TO, "max_results": 33})));
        assert!(!validator.is_valid(&json!({"from": FROM})));
        Ok(())
    }
}
