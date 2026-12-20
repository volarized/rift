//! The requests and results of a flow read: paths of edges between two endpoints.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::context::ReadContext;
use crate::identity::{SourceAddress, SymbolAddress};
use crate::mcp_edges::CandidateEdge;
use crate::read::{ExactKind, ReadWarning};
use crate::revision::Revision;
use crate::symbol_read::{SymbolBinding, SymbolUnavailableReason};

/// Most flows one answer lists.
pub const FLOWS_MAX_RESULTS: u64 = 32;
/// Flows one answer lists when the request names no `max_results`.
pub const FLOWS_MAX_RESULTS_DEFAULT: u64 = 5;
/// Most flows the pages before the requested one may hold: a later page is refused, since
/// the walk enumerates every flow of the earlier pages.
pub const FLOWS_SKIPPED_MAX: u64 = 1024;

/// Accepts a flows page: from 1, with at most [`FLOWS_SKIPPED_MAX`] flows before it.
///
/// # Errors
/// Returns an invalid request naming the largest page for `max_results`.
pub fn accept_flows_page(page: u64, max_results: u64) -> Result<(), rift_error::RiftError> {
    let per_page = max_results.max(1);
    let largest = FLOWS_SKIPPED_MAX / per_page + 1;
    if page == 0 || page.saturating_sub(1).saturating_mul(per_page) > FLOWS_SKIPPED_MAX {
        return rift_error::errors::server::read_invalid()
            .field("page")
            .violation(format!(
                "expected a page from 1 to {largest} for max_results {max_results}, received {page}"
            ))
            .fail();
    }
    Ok(())
}

/// One flow endpoint: a symbol address, a source address, or a symbol with selectors.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(untagged)]
pub enum FlowEndpoint {
    /// Every selected candidate of a public symbol address.
    Symbol(SymbolAddress),
    /// The contribution at this source, or the callable scope it selects by range or fileless
    /// key.
    Source(SourceAddress),
    /// A symbol address narrowed by a source and a candidate binding.
    Selection(FlowSelection),
}

impl FlowEndpoint {
    /// The source this endpoint selects, when it names one.
    #[must_use]
    pub const fn source(&self) -> Option<&SourceAddress> {
        match self {
            Self::Symbol(_) => None,
            Self::Source(source) => Some(source),
            Self::Selection(selection) => selection.source.as_ref(),
        }
    }

    /// The source this endpoint selects, for rewriting to another connection's selectors.
    pub const fn source_mut(&mut self) -> Option<&mut SourceAddress> {
        match self {
            Self::Symbol(_) => None,
            Self::Source(source) => Some(source),
            Self::Selection(selection) => selection.source.as_mut(),
        }
    }

    /// Whether this endpoint, as an answer wrote it, is the `requested` one: the same
    /// endpoint, or the same with the worktree named where `requested` selects the served
    /// worktree with `worktree=local`.
    #[must_use]
    pub fn echoes(&self, requested: &Self) -> bool {
        if self == requested {
            return true;
        }
        let (Some(answered), Some(selected)) = (self.source(), requested.source()) else {
            return false;
        };
        if !answered.names_served_worktree(selected) {
            return false;
        }
        let mut served = self.clone();
        match (
            served.source_mut(),
            answered.with_selector("worktree", "local"),
        ) {
            (Some(source), Ok(local)) => *source = local,
            _ => return false,
        }
        &served == requested
    }
}

/// One end of a flow in a `flows` call: a symbol address or a source address.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(untagged)]
pub enum FlowAddress {
    /// Every source of a symbol.
    Symbol(SymbolAddress),
    /// The source at this address, or the callable scope its range selects.
    Source(SourceAddress),
}

impl From<FlowAddress> for FlowEndpoint {
    fn from(address: FlowAddress) -> Self {
        match address {
            FlowAddress::Symbol(symbol) => Self::Symbol(symbol),
            FlowAddress::Source(source) => Self::Source(source),
        }
    }
}

/// Finds the paths from one symbol or source to another along their edges.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.109"))]
#[schemars(extend("examples" = [
    {"from": "rift://symbol/rust/example_project/config#load_default_config", "to": "rift://symbol/rust/example_project/config#parse_config"},
    {"from": "rift://source?namespace=local&path=src/config.rs#412-515", "to": "rift://symbol/rust/example_project/config#parse_config", "context": "worktree=agent-a"}
]))]
pub struct FlowsParams {
    /// The worktree, commit or package release to read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("description" = crate::context::CONTEXT_DESCRIPTION))]
    pub context: Option<ReadContext>,
    /// Address of a symbol or a source.
    pub from: FlowAddress,
    /// Address of a symbol or a source.
    pub to: FlowAddress,
    /// Page of the answer. Starts at 1.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Flows per page, at most 32.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = FLOWS_MAX_RESULTS))]
    pub max_results: u64,
}

impl FlowsParams {
    /// The flow read this call selects: the namespace of its context, and the release of
    /// its package or `commit`, the commit its `revision` names, resolved by the caller.
    ///
    /// # Errors
    /// Returns the refusal of [`crate::identity::candidate_context`].
    pub fn request(
        &self,
        commit: Option<Revision>,
    ) -> Result<FlowsToolParams, rift_error::RiftError> {
        let (context, release) = crate::identity::candidate_context(self.context.as_ref())?;
        Ok(FlowsToolParams {
            context,
            registry: None,
            from: self.from.clone().into(),
            to: self.to.clone().into(),
            revision: release.or(commit),
            page: self.page,
            max_results: self.max_results,
        })
    }
}

/// A symbol address with the `symbols` candidate selectors.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [
    {"fqdn": "rift://symbol/typescript/@acme/ui/src/Button#Button", "source": "rift://source?namespace=local&path=src/Button.tsx#37-127"}
]))]
pub struct FlowSelection {
    /// Public symbol address.
    pub fqdn: SymbolAddress,
    /// Selects one contribution, or a callable scope inside it by range or fileless key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceAddress>,
    /// Complete resolver binding of one candidate. Partial bindings do not match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<SymbolBinding>,
}

/// Reads the paths of edges that lead from one endpoint to another at one namespace and
/// revision: the request of the global API and of a resolved `flows` call.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.109"))]
#[schemars(extend("examples" = [
    {"from": "rift://source?namespace=local&path=src/Button.tsx#37-127", "to": "rift://symbol/typescript/@acme/ui/src/label#formatLabel"},
    {"from": {"fqdn": "rift://symbol/typescript/@acme/ui/src/Button#Button"}, "to": "rift://symbol/tailwind/src/theme#beacon"}
]))]
pub struct FlowsToolParams {
    /// Source owner selected for this read. Omitted selects the served project.
    #[serde(
        default,
        deserialize_with = "crate::identity::deserialize_mcp_context",
        skip_serializing_if = "crate::identity::SymbolNamespace::is_local"
    )]
    #[schemars(with = "crate::identity::SymbolNamespace<crate::identity::KnownRegistry>")]
    #[schemars(extend("default" = {"kind": "local"}))]
    pub context: crate::identity::SymbolNamespace,

    /// Selects the defining registry of a package pair.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<crate::identity::KnownRegistry>,
    /// Where each flow starts: a symbol address, a source address, or an endpoint object.
    pub from: FlowEndpoint,
    /// Where each flow ends. An exact source filters established paths.
    pub to: FlowEndpoint,
    /// State of the selected workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    /// Page of the answer. Starts at 1.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Flows per page, at most 32.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = FLOWS_MAX_RESULTS))]
    pub max_results: u64,
}

/// One step of a candidate flow: the symbol it reaches and the exact kind that reached it.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateFlowStep {
    /// Public address of the step's symbol.
    pub symbol: SymbolAddress,
    /// Exact kind of the edge from the step before. Absent on the first step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ExactKind>,
    /// Contribution or callable scope of the step, when the address leaves several choices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceAddress>,
    /// Candidate binding of the step, when several candidates share the address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<SymbolBinding>,
}

/// One path of edges between two endpoints.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateFlow {
    /// Steps in order: the start first, the end last.
    #[schemars(length(min = 2))]
    pub steps: Vec<CandidateFlowStep>,
}

/// The flows between two endpoints, or a typed cause of unavailability.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(transform = crate::schema::require_result_object)]
#[schemars(extend("examples" = [
    {
        "from": "rift://symbol/typescript/@acme/ui/src/Button#Button",
        "to": "rift://symbol/typescript/@acme/ui/src/label#formatLabel",
        "revision": "aaaaaaaaaaaaaaaa.1",
        "page": 1,
        "flows": [{"steps": [
            {"symbol": "rift://symbol/typescript/@acme/ui/src/Button#Button"},
            {"symbol": "rift://symbol/typescript/@acme/ui/src/label#formatLabel", "kind": "calls"}
        ]}]
    },
    {
        "outcome": "unavailable",
        "from": "rift://symbol/typescript/@acme/ui/src/label#formatLabel",
        "to": "rift://symbol/typescript/@acme/ui/src/Button#Button",
        "revision": "aaaaaaaaaaaaaaaa.1",
        "reason": "no_results_found"
    }
]))]
pub enum FlowsToolResult {
    /// An endpoint selection failed, or the read found no flow.
    Unavailable {
        /// What the answer read, as its context line names it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<crate::context::AnswerContext>,
        /// The requested start.
        from: FlowEndpoint,
        /// The requested end.
        to: FlowEndpoint,
        /// Publication the selection was attempted in.
        revision: Revision,
        /// `no_results_found` when an endpoint or the walk found nothing; otherwise the typed
        /// selection or read failure.
        reason: SymbolUnavailableReason,
        /// Competing claims where a branch stopped, one edge per claim.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unresolved: Vec<CandidateEdge>,
        /// Read conditions recorded in the server log.
        #[serde(skip)]
        warnings: Vec<ReadWarning>,
    },
    /// Both endpoints are selected and the walk ran.
    #[serde(untagged)]
    Flows {
        /// What the answer read, as its context line names it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<crate::context::AnswerContext>,
        /// The requested start.
        from: FlowEndpoint,
        /// The requested end.
        to: FlowEndpoint,
        /// Publication the walk read.
        revision: Revision,
        /// Distinct flows, shortest first.
        #[schemars(length(max = FLOWS_MAX_RESULTS))]
        flows: Vec<CandidateFlow>,
        /// Page of the answer. Starts at 1.
        #[serde(default = "default_page")]
        page: u64,
        /// Whether a flow follows the last one of this page.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        more: bool,

        /// Competing claims where a branch stopped, one edge per claim.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unresolved: Vec<CandidateEdge>,
        /// Read conditions recorded in the server log.
        #[serde(skip)]
        warnings: Vec<ReadWarning>,
    },
}

impl FlowsToolResult {
    /// The answer for `request` when an endpoint selection failed or the read found nothing.
    #[must_use]
    pub fn unavailable(
        request: &FlowsToolParams,
        revision: Revision,
        reason: SymbolUnavailableReason,
    ) -> Self {
        Self::Unavailable {
            context: None,
            from: request.from.clone(),
            to: request.to.clone(),
            revision,
            reason,
            unresolved: Vec::new(),
            warnings: Vec::new(),
        }
    }

    /// Restores the endpoints exactly as `request` spelled them.
    pub fn echo(&mut self, request: &FlowsToolParams) {
        let (Self::Unavailable { from, to, .. } | Self::Flows { from, to, .. }) = self;
        from.clone_from(&request.from);
        to.clone_from(&request.to);
    }

    /// The requested start and end.
    #[must_use]
    pub const fn endpoints(&self) -> (&FlowEndpoint, &FlowEndpoint) {
        match self {
            Self::Unavailable { from, to, .. } | Self::Flows { from, to, .. } => (from, to),
        }
    }

    /// Competing claims where a branch stopped, one edge per claim.
    #[must_use]
    pub fn unresolved(&self) -> &[CandidateEdge] {
        match self {
            Self::Unavailable { unresolved, .. } | Self::Flows { unresolved, .. } => unresolved,
        }
    }

    /// Competing claims where a branch stopped, for rewriting their sources.
    pub const fn unresolved_mut(&mut self) -> &mut Vec<CandidateEdge> {
        match self {
            Self::Unavailable { unresolved, .. } | Self::Flows { unresolved, .. } => unresolved,
        }
    }

    /// What the answer read, as its context line names it.
    #[must_use]
    pub const fn context(&self) -> Option<&crate::context::AnswerContext> {
        match self {
            Self::Unavailable { context, .. } | Self::Flows { context, .. } => context.as_ref(),
        }
    }

    /// What the answer read, to set or amend.
    pub const fn context_mut(&mut self) -> &mut Option<crate::context::AnswerContext> {
        match self {
            Self::Unavailable { context, .. } | Self::Flows { context, .. } => context,
        }
    }

    /// Read conditions recorded in the server log.
    pub const fn warnings_mut(&mut self) -> &mut Vec<ReadWarning> {
        match self {
            Self::Unavailable { warnings, .. } | Self::Flows { warnings, .. } => warnings,
        }
    }

    /// Checks that an answer echoes the requested endpoints and lists flows within its bounds.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &FlowsToolParams) -> bool {
        let (Self::Unavailable { revision, .. } | Self::Flows { revision, .. }) = self;
        let (from, to) = self.endpoints();
        let echoed = from.echoes(&request.from)
            && to.echoes(&request.to)
            && (revision.answers_for(&request.context)
                || (request.context.is_local()
                    && request.from.source().is_some_and(|source| {
                        source.namespace() != crate::identity::SourceNamespace::Local
                    })))
            && request.revision.as_ref().is_none_or(|requested| {
                requested == revision
                    || matches!(
                        (requested.point(), revision.point()),
                        (
                            crate::revision::RevisionPoint::Reference(_),
                            crate::revision::RevisionPoint::Commit(_)
                        )
                    )
            });
        let Self::Flows { flows, .. } = self else {
            return echoed;
        };
        let endpoint_matches = |endpoint: &FlowEndpoint, step: &CandidateFlowStep| match endpoint {
            FlowEndpoint::Symbol(symbol) => step.symbol == *symbol,
            FlowEndpoint::Selection(selection) => step.symbol == selection.fqdn,
            FlowEndpoint::Source(_) => true,
        };
        let steps = |flow: &CandidateFlow| {
            flow.steps
                .first()
                .is_some_and(|step| endpoint_matches(&request.from, step))
                && flow
                    .steps
                    .last()
                    .is_some_and(|step| endpoint_matches(&request.to, step))
                && u64::try_from(flow.steps.len()).is_ok_and(|steps| steps >= 2)
                && flow
                    .steps
                    .iter()
                    .enumerate()
                    .all(|(index, step)| step.kind.is_some() == (index > 0))
        };
        echoed
            && u64::try_from(flows.len()).is_ok_and(|count| count <= request.max_results)
            && flows.iter().all(steps)
            && flows
                .windows(2)
                .all(|pair| pair[0].steps.len() <= pair[1].steps.len())
    }
}

fn default_max_results() -> u64 {
    FLOWS_MAX_RESULTS_DEFAULT
}

const fn default_page() -> u64 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const FROM: &str = "rift://symbol/rust/app#main";
    const TO: &str = "rift://symbol/rust/app/parser#parse";
    const TREE: &str = "4e1b6c1ab5d6ddbd.1764460800000123";

    #[test]
    fn selected_context_and_revision_bind_the_flow_answer() -> Result<(), Box<dyn std::error::Error>>
    {
        let owner =
            crate::identity::SymbolNamespace::registry_package("cargo", "crates.io", "demo")?;
        let revision = crate::revision::Revision::release(&owner, "1.0.0")?;
        let mut request: FlowsToolParams = serde_json::from_value(json!({
            "from": FROM, "to": TO, "context": owner, "revision": revision
        }))?;
        let answer: FlowsToolResult = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": revision,
            "flows": [{"steps": [{"symbol":FROM},{"symbol":TO,"kind":"calls"}]}]
        }))?;
        assert!(answer.is_valid_for_request(&request));
        request.context =
            crate::identity::SymbolNamespace::registry_package("cargo", "crates.io", "other")?;
        assert!(!answer.is_valid_for_request(&request));
        assert_eq!(answer.endpoints(), (&request.from, &request.to));
        Ok(())
    }

    #[test]
    fn reference_requests_accept_resolved_commits() -> Result<(), Box<dyn std::error::Error>> {
        let request: FlowsToolParams = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": "main"
        }))?;
        let mut answer: FlowsToolResult = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": "a".repeat(40), "flows": []
        }))?;
        assert!(answer.is_valid_for_request(&request));
        let FlowsToolResult::Flows { revision, .. } = &mut answer else {
            return Err("flow answer".into());
        };
        *revision = Revision::parse(TREE)?;
        assert!(!answer.is_valid_for_request(&request));
        Ok(())
    }

    #[test]
    fn a_served_worktree_endpoint_accepts_the_worktree_the_answer_names()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = |worktree: &str, path: &str| {
            format!(
                "rift://source?namespace=local&project=local&worktree={worktree}&path={path}#0-4"
            )
        };
        let request: FlowsToolParams = serde_json::from_value(json!({
            "from": source("local", "a.rs"), "to": TO
        }))?;
        let answer = |from: String| -> Result<FlowsToolResult, serde_json::Error> {
            serde_json::from_value(json!({"from": from, "to": TO, "revision": TREE, "flows": []}))
        };
        assert!(answer(source("local", "a.rs"))?.is_valid_for_request(&request));
        assert!(answer(source("agent-a", "a.rs"))?.is_valid_for_request(&request));
        assert!(!answer(source("agent-a", "b.rs"))?.is_valid_for_request(&request));
        let named: FlowsToolParams = serde_json::from_value(json!({
            "from": source("agent-a", "a.rs"), "to": TO
        }))?;
        assert!(!answer(source("codex-1", "a.rs"))?.is_valid_for_request(&named));
        Ok(())
    }

    #[test]
    fn flows_join_the_requested_pair_shortest_first() -> Result<(), Box<dyn std::error::Error>> {
        let request: FlowsToolParams = serde_json::from_value(json!({"from": FROM, "to": TO}))?;
        assert_eq!(request.max_results, FLOWS_MAX_RESULTS_DEFAULT);
        let middle = "rift://symbol/rust/app/config#load";
        let answer: FlowsToolResult = serde_json::from_value(json!({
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
        let mut unrelated = serde_json::to_value(&answer)?;
        unrelated["flows"][0]["steps"][1]["symbol"] = json!(FROM);
        assert!(
            !serde_json::from_value::<FlowsToolResult>(unrelated)?.is_valid_for_request(&request)
        );
        let unlabeled: FlowsToolResult = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": TREE,
            "flows": [{"steps": [{"symbol": FROM}, {"symbol": TO}]}]
        }))?;
        assert!(!unlabeled.is_valid_for_request(&request));
        let reversed: FlowsToolResult = serde_json::from_value(json!({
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
        let schema = serde_json::to_value(schemars::schema_for!(FlowsToolParams))?;
        let validator = jsonschema::validator_for(&schema)?;
        assert!(validator.is_valid(&json!({"from": FROM, "to": TO, "max_results": 32})));
        assert!(!validator.is_valid(&json!({"from": FROM, "to": TO, "max_results": 33})));
        assert!(!validator.is_valid(&json!({"from": FROM})));
        Ok(())
    }

    #[test]
    fn selected_flow_pages_retain_sources_bindings_and_page()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = "rift://source?namespace=cargo&registry=crates.io&package=demo&revision=1.0.0&path=src/lib.rs#0-20";
        let request: FlowsToolParams = serde_json::from_value(json!({
            "from": {"fqdn": FROM, "source": source, "binding": {"resolver":"selected"}},
            "to": source, "page": 2
        }))?;
        let answer = json!({"from":request.from,"to":request.to,"revision":"pkg:cargo/demo@1.0.0",
            "flows":[{"steps":[{"symbol":FROM,"source":source,"binding":{"resolver":"selected"}}, {"symbol":TO,"kind":"calls","source":source}]}],
            "page": 2, "more": true});
        let decoded: FlowsToolResult = serde_json::from_value(answer.clone())?;
        assert!(decoded.is_valid_for_request(&request));
        assert_eq!(serde_json::to_value(decoded)?, answer);
        assert_eq!(serde_json::to_value(request)?["page"], 2);
        Ok(())
    }

    #[test]
    fn a_flows_call_takes_addresses_a_context_and_a_page() -> Result<(), Box<dyn std::error::Error>>
    {
        let call: FlowsParams = serde_json::from_value(json!({"from": FROM, "to": TO}))?;
        assert_eq!(
            (call.page, call.max_results),
            (1, FLOWS_MAX_RESULTS_DEFAULT)
        );
        let request = call.request(None)?;
        assert_eq!(
            request.from,
            FlowEndpoint::Symbol(SymbolAddress::parse(FROM)?)
        );
        assert!(request.context.is_local() && request.revision.is_none());
        let source = "rift://source?namespace=local&path=src/app.rs#0-20";
        let call: FlowsParams = serde_json::from_value(json!({
            "from": source, "to": TO, "page": 3, "max_results": 32, "context": "package=pkg:cargo/demo@1.0.0"
        }))?;
        let request = call.request(None)?;
        assert!(matches!(request.from, FlowEndpoint::Source(_)));
        assert_eq!((request.page, request.max_results), (3, 32));
        assert!(!request.context.is_local() && request.revision.is_some());
        let schema = serde_json::to_value(schemars::schema_for!(FlowsParams))?;
        let validator = jsonschema::validator_for(&schema)?;
        for example in schema["examples"].as_array().ok_or("examples")? {
            assert!(validator.is_valid(example), "{example}");
            serde_json::from_value::<FlowsParams>(example.clone())?;
        }
        for refused in [
            json!({"from": FROM, "to": TO, "max_results": 33}),
            json!({"from": FROM, "to": TO, "page": 0}),
        ] {
            assert!(!validator.is_valid(&refused), "{refused}");
        }
        Ok(())
    }

    #[test]
    fn a_flows_page_past_the_skipped_bound_names_the_largest_page() {
        assert!(accept_flows_page(1, 5).is_ok());
        assert!(accept_flows_page(205, 5).is_ok());
        for (page, max_results, largest) in [(206, 5, 205), (0, 5, 205), (1 << 40, 32, 33)] {
            let refused = accept_flows_page(page, max_results)
                .err()
                .map(|error| error.to_string())
                .unwrap_or_default();
            assert!(
                refused.contains(&format!(
                    "expected a page from 1 to {largest} for max_results {max_results}, received {page}"
                )),
                "{refused}"
            );
        }
    }

    #[test]
    fn local_flow_endpoints_parse_by_shape_and_answers_echo_them()
    -> Result<(), Box<dyn std::error::Error>> {
        let from = "rift://symbol/typescript/app#main";
        let to = "rift://source?namespace=local&path=src/app.ts#40-90";
        let request: FlowsToolParams = serde_json::from_value(json!({
            "from": from,
            "to": {"fqdn": "rift://symbol/typescript/app#parse", "source": to}
        }))?;
        assert!(matches!(request.from, FlowEndpoint::Symbol(_)));
        assert_eq!(
            request.to.source().map(ToString::to_string).as_deref(),
            Some(to)
        );
        let source: FlowsToolParams =
            serde_json::from_value(json!({"from": to, "to": from, "max_results": 2}))?;
        assert!(matches!(source.from, FlowEndpoint::Source(_)));
        let walked: FlowsToolResult = serde_json::from_value(json!({
            "from": source.from, "to": source.to, "revision": TREE,
            "flows": [
                {"steps": [{"symbol": from}, {"symbol": from, "kind": "calls"}]},
                {"steps": [
                    {"symbol": from},
                    {"symbol": "rift://symbol/typescript/app#load", "kind": "aliases"},
                    {"symbol": from, "kind": "calls"}
                ]}
            ]
        }))?;
        assert!(walked.is_valid_for_request(&source));
        assert!(!walked.is_valid_for_request(&request), "another pair");
        let mut unavailable = FlowsToolResult::unavailable(
            &request,
            Revision::parse(TREE)?,
            SymbolUnavailableReason::Selection,
        );
        assert_eq!(
            serde_json::to_value(&unavailable)?["outcome"],
            json!("unavailable")
        );
        unavailable.echo(&source);
        assert!(unavailable.is_valid_for_request(&source));
        let schema = serde_json::to_value(schemars::schema_for!(FlowsToolParams))?;
        let validator = jsonschema::validator_for(&schema)?;
        for example in schema["examples"].as_array().ok_or("examples")? {
            assert!(validator.is_valid(example), "{example}");
            serde_json::from_value::<FlowsToolParams>(example.clone())?;
        }
        assert!(!validator.is_valid(&json!({"from": from, "to": from, "max_results": 33})));
        let output = serde_json::to_value(schemars::schema_for!(FlowsToolResult))?;
        let validator = jsonschema::validator_for(&output)?;
        for example in output["examples"].as_array().ok_or("examples")? {
            assert!(validator.is_valid(example), "{example}");
            serde_json::from_value::<FlowsToolResult>(example.clone())?;
        }
        Ok(())
    }
}
