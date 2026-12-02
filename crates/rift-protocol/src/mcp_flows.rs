//! The MCP request and result of a flow read: paths of call edges between a pair of symbols.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::{Registry, SymbolIdentity};
use crate::read::{ReadWarning, SymbolId};
use crate::revision::Revision;
use crate::symbol_read::deserialize_symbol_id;

/// Most flows one answer lists.
pub const FLOWS_MAX_RESULTS: u64 = 32;
/// Flows one answer lists when the request names no `max_results`.
pub const FLOWS_MAX_RESULTS_DEFAULT: u64 = 5;
/// Most steps one flow lists: the call hops a flow walk follows, plus its first symbol.
pub const FLOW_STEPS_MAX: u64 = 9;

/// Reads the paths of call edges that lead from one symbol to another at a selected revision.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.109"))]
#[schemars(extend("examples" = [
    {"from": "rift://symbol/local/rust/app#main", "to": "rift://symbol/local/rust/app/parser#parse"}
]))]
pub struct FlowsParams {
    /// The symbol each flow starts at: the first caller.
    #[serde(deserialize_with = "deserialize_symbol_id")]
    #[schemars(with = "SymbolIdentity")]
    pub from: SymbolId,
    /// The symbol each flow ends at: the last callee. It belongs to the owner of `from`.
    #[serde(deserialize_with = "deserialize_symbol_id")]
    #[schemars(with = "SymbolIdentity")]
    pub to: SymbolId,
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
    /// The symbols of the path in call order: `from` first, `to` last, each calling the next.
    #[schemars(length(min = 2, max = FLOW_STEPS_MAX))]
    #[schemars(with = "Vec<SymbolIdentity>")]
    pub steps: Vec<SymbolId>,
}

/// The flows between a pair of symbols, shortest first.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [
    {
        "from": "rift://symbol/local/rust/app#main",
        "to": "rift://symbol/local/rust/app/parser#parse",
        "revision": "rift://revision/tree/4e1b6c1ab5d6ddbdd1d7e3a7e38fc1bf1d2a35c6a1b0a7c8a4e0bd0c7a9b6f11",
        "flows": [{"steps": [
            "rift://symbol/local/rust/app#main",
            "rift://symbol/local/rust/app/config#load",
            "rift://symbol/local/rust/app/parser#parse"
        ]}]
    }
]))]
pub struct FlowsResult {
    /// The requested first caller.
    #[serde(deserialize_with = "deserialize_symbol_id")]
    #[schemars(with = "SymbolIdentity")]
    pub from: SymbolId,
    /// The requested last callee.
    #[serde(deserialize_with = "deserialize_symbol_id")]
    #[schemars(with = "SymbolIdentity")]
    pub to: SymbolId,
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
        self.from == request.from
            && self.to == request.to
            && u64::try_from(self.flows.len()).is_ok_and(|count| count <= request.max_results)
            && self.flows.iter().all(|flow| {
                flow.steps.first() == Some(&request.from)
                    && flow.steps.last() == Some(&request.to)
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

    const FROM: &str = "rift://symbol/local/rust/app#main";
    const TO: &str = "rift://symbol/local/rust/app/parser#parse";
    const TREE: &str =
        "rift://revision/tree/4e1b6c1ab5d6ddbdd1d7e3a7e38fc1bf1d2a35c6a1b0a7c8a4e0bd0c7a9b6f11";

    #[test]
    fn flows_join_the_requested_pair_shortest_first() -> Result<(), Box<dyn std::error::Error>> {
        let request: FlowsParams = serde_json::from_value(json!({"from": FROM, "to": TO}))?;
        assert_eq!(request.max_results, FLOWS_MAX_RESULTS_DEFAULT);
        let middle = "rift://symbol/local/rust/app/config#load";
        let answer: FlowsResult = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": TREE,
            "flows": [{"steps": [FROM, TO]}, {"steps": [FROM, middle, TO]}]
        }))?;
        assert!(answer.is_valid_for_request(&request));
        let reversed: FlowsResult = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": TREE,
            "flows": [{"steps": [FROM, middle, TO]}, {"steps": [FROM, TO]}]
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
