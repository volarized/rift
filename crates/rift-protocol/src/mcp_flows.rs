//! The requests and results of a flow read: paths of edges between two endpoints.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::context::ReadContext;
use crate::identity::{SourceAddress, SymbolAddress};
use crate::read::{ExactKind, ProjectPath, ReadWarning};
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
    /// Address of a symbol or a source.
    pub from: FlowEndpoint,
    /// Address of a symbol or a source.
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
    /// Repository-relative path of the step's declaration, when the project holds it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<ProjectPath>,
    /// One-based line where the step's declaration begins, with `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64))]
    pub line: Option<u64>,
    /// Name of the package or runtime release that holds the declaration, when it is outside
    /// the project, as in `stdlib/rust@1.98.1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<String>,
}

/// A symbol whose calls have several possible targets, so the walk does not follow them.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SeveralTargets {
    /// Public address of the calling symbol.
    pub symbol: SymbolAddress,
    /// Calls in the symbol that have several possible targets.
    #[schemars(range(min = 1_u64))]
    pub calls: u64,
}

/// One path of edges between two endpoints.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateFlow {
    /// Steps in order: the start first, the end last.
    #[schemars(length(min = 2))]
    pub steps: Vec<CandidateFlowStep>,
}

/// The flows between two endpoints, or the typed cause of a failed read.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(transform = crate::schema::require_result_object)]
#[schemars(extend("examples" = [
    {
        "from": "rift://symbol/typescript/@acme/ui/src/Button#Button",
        "to": "rift://symbol/typescript/@acme/ui/src/label#formatLabel",
        "flows": [{"steps": [
            {"symbol": "rift://symbol/typescript/@acme/ui/src/Button#Button"},
            {"symbol": "rift://symbol/typescript/@acme/ui/src/label#formatLabel", "kind": "calls"}
        ]}],
        "total": 1,
        "page": 1,
        "pages": 1
    },
    {
        "from": "rift://symbol/typescript/@acme/ui/src/label#formatLabel",
        "to": "rift://symbol/typescript/@acme/ui/src/Button#Button",
        "flows": [],
        "total": 0,
        "page": 1,
        "pages": 0
    }
]))]
pub enum FlowsToolResult {
    /// An endpoint selection or the read failed. A walk that finds no flow is `Flows`.
    Unavailable {
        /// What the answer read, as its context line names it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<crate::context::AnswerContext>,
        /// The requested start.
        from: FlowEndpoint,
        /// The requested end.
        to: FlowEndpoint,
        /// The typed selection or read failure.
        reason: SymbolUnavailableReason,
        /// Conditions affecting the available steps.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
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
        /// Distinct flows of this page, shortest first.
        #[schemars(length(max = FLOWS_MAX_RESULTS))]
        flows: Vec<CandidateFlow>,
        /// Flows in all pages. Absent when there are too many to count.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
        /// The page this answer serves, from 1.
        #[serde(default = "default_page")]
        page: u64,
        /// Pages in all. Without a flow, the pages of `several_targets` when they fill more
        /// than one, else zero. Absent without `total`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pages: Option<u64>,
        /// Symbols with calls the walk did not follow because each has several possible
        /// targets, when it found no flow: those of this page, in address order. Read their
        /// edges to see the targets.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[schemars(length(max = FLOWS_MAX_RESULTS))]
        several_targets: Vec<SeveralTargets>,
        /// Conditions affecting the available steps.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<ReadWarning>,
    },
}

impl FlowsToolResult {
    /// The answer for `request` when an endpoint selection or the read failed.
    #[must_use]
    pub fn unavailable(request: &FlowsToolParams, reason: SymbolUnavailableReason) -> Self {
        Self::Unavailable {
            context: None,
            from: request.from.clone(),
            to: request.to.clone(),
            reason,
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

    /// Checks that an answer echoes the requested endpoints, names the state the request
    /// selects and lists flows within its bounds. A walk that found no flow is a `Flows`
    /// answer, so `Unavailable` never carries `no_results_found`.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &FlowsToolParams) -> bool {
        let echoed = self.endpoints() == (&request.from, &request.to)
            && names_requested_state(self.context(), request)
            && !matches!(
                self,
                Self::Unavailable {
                    reason: SymbolUnavailableReason::NoResultsFound,
                    ..
                }
            );
        let Self::Flows {
            flows,
            total,
            page,
            pages,
            several_targets,
            ..
        } = self
        else {
            return echoed;
        };
        let per_page = request.max_results.max(1);
        // An answer without a total lists a full page.
        let listed = total.map_or(per_page, |total| {
            total
                .saturating_sub(page.saturating_sub(1).saturating_mul(per_page))
                .min(per_page)
        });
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
            && *page == request.page
            && match (total, pages) {
                (Some(0), Some(pages)) => {
                    callers_fill_page(several_targets.len(), (*page, *pages), per_page)
                }
                _ => {
                    several_targets.is_empty()
                        && *pages == total.map(|total| total.div_ceil(per_page))
                }
            }
            && u64::try_from(flows.len()).is_ok_and(|count| count == listed)
            && flows.iter().all(steps)
            && flows
                .windows(2)
                .all(|pair| pair[0].steps.len() <= pair[1].steps.len())
    }
}

/// Whether `listed` callers can stand on this page of a walk that found no flow. Callers that
/// fit on one page count no pages; of more, each page before the last is full.
fn callers_fill_page(listed: usize, (page, pages): (u64, u64), per_page: u64) -> bool {
    let Ok(listed) = u64::try_from(listed) else {
        return false;
    };
    match pages {
        0 => listed <= per_page && (page == 1 || listed == 0),
        1 => false,
        _ if page < pages => listed == per_page,
        _ if page == pages => (1..=per_page).contains(&listed),
        _ => listed == 0,
    }
}

/// Whether `context` names the namespace, release and commit `request` selects. An answer
/// that read no checkout, as the global index gives, carries no context; a request for a
/// commit or reference needs the commit the context names.
fn names_requested_state(
    context: Option<&crate::context::AnswerContext>,
    request: &FlowsToolParams,
) -> bool {
    use crate::revision::RevisionPoint;

    let requested = request.revision.as_ref().map(Revision::point);
    let Some(context) = context else {
        return !matches!(
            requested,
            Some(RevisionPoint::Commit(_) | RevisionPoint::Reference(_))
        );
    };
    let Ok((owner, release)) = crate::identity::candidate_context(Some(&context.value)) else {
        return false;
    };
    let released = match requested {
        Some(RevisionPoint::Release(..)) => release.as_ref() == request.revision.as_ref(),
        _ => release.is_none(),
    };
    let committed = match requested {
        Some(RevisionPoint::Commit(commit)) => context.commit.as_deref() == Some(commit),
        Some(RevisionPoint::Reference(_)) => context.commit.is_some(),
        _ => true,
    };
    owner == request.context && released && committed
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

    /// A `Flows` answer for the test pair that found nothing, read at `context`.
    fn answer_at(context: Option<serde_json::Value>) -> Result<FlowsToolResult, serde_json::Error> {
        let mut answer = json!({"from": FROM, "to": TO, "flows": [],
            "total": 0, "page": 1, "pages": 0});
        if let Some(context) = context {
            answer["context"] = context;
        }
        serde_json::from_value(answer)
    }

    #[test]
    fn selected_context_and_release_bind_the_flow_answer() -> Result<(), Box<dyn std::error::Error>>
    {
        let owner =
            crate::identity::SymbolNamespace::registry_package("cargo", "crates.io", "demo")?;
        let revision = Revision::release(&owner, "1.0.0")?;
        let mut request: FlowsToolParams = serde_json::from_value(json!({
            "from": FROM, "to": TO, "context": owner, "revision": revision
        }))?;
        let at = |value: &str| json!({"value": value, "worktree": "/work/example-project"});
        let answer = answer_at(Some(at("package=pkg:cargo/demo@1.0.0")))?;
        assert!(answer.is_valid_for_request(&request));
        for other in [
            "package=pkg:cargo/demo@2.0.0",
            "package=pkg:cargo/other@1.0.0",
            "worktree=.",
        ] {
            assert!(
                !answer_at(Some(at(other)))?.is_valid_for_request(&request),
                "{other}"
            );
        }
        request.context =
            crate::identity::SymbolNamespace::registry_package("cargo", "crates.io", "other")?;
        assert!(!answer.is_valid_for_request(&request));
        assert_eq!(answer.endpoints(), (&request.from, &request.to));
        Ok(())
    }

    #[test]
    fn requested_commits_bind_the_flow_answer() -> Result<(), Box<dyn std::error::Error>> {
        let (commit, other) = ("a".repeat(40), "b".repeat(40));
        let read = |commit: Option<&str>| {
            let mut context =
                json!({"value": "revision=main", "worktree": "/work/example-project"});
            if let Some(commit) = commit {
                context["commit"] = json!(commit);
            }
            answer_at(Some(context))
        };
        for revision in [commit.as_str(), "main"] {
            let request: FlowsToolParams = serde_json::from_value(json!({
                "from": FROM, "to": TO, "revision": revision
            }))?;
            assert!(read(Some(&commit))?.is_valid_for_request(&request));
            assert!(!read(None)?.is_valid_for_request(&request), "no commit");
            assert!(
                !answer_at(None)?.is_valid_for_request(&request),
                "no context"
            );
        }
        let request: FlowsToolParams = serde_json::from_value(json!({
            "from": FROM, "to": TO, "revision": commit
        }))?;
        assert!(!read(Some(&other))?.is_valid_for_request(&request));
        Ok(())
    }

    #[test]
    fn a_failed_read_is_never_the_no_flow_answer() -> Result<(), Box<dyn std::error::Error>> {
        let request: FlowsToolParams = serde_json::from_value(json!({"from": FROM, "to": TO}))?;
        let failed = FlowsToolResult::unavailable(&request, SymbolUnavailableReason::ReadFailed);
        assert!(failed.is_valid_for_request(&request));
        let nothing =
            FlowsToolResult::unavailable(&request, SymbolUnavailableReason::NoResultsFound);
        assert!(!nothing.is_valid_for_request(&request));
        assert!(answer_at(None)?.is_valid_for_request(&request));
        Ok(())
    }

    #[test]
    fn flows_join_the_requested_pair_shortest_first() -> Result<(), Box<dyn std::error::Error>> {
        let request: FlowsToolParams = serde_json::from_value(json!({"from": FROM, "to": TO}))?;
        assert_eq!(request.max_results, FLOWS_MAX_RESULTS_DEFAULT);
        let middle = "rift://symbol/rust/app/config#load";
        let answer: FlowsToolResult = serde_json::from_value(json!({
            "from": FROM, "to": TO,
            "flows": [
                {"steps": [{"symbol": FROM}, {"symbol": TO, "kind": "calls"}]},
                {"steps": [
                    {"symbol": FROM},
                    {"symbol": middle, "kind": "calls"},
                    {"symbol": TO, "kind": "calls"}
                ]}
            ],
            "total": 2, "page": 1, "pages": 1
        }))?;
        assert!(answer.is_valid_for_request(&request));
        let mut unrelated = serde_json::to_value(&answer)?;
        unrelated["flows"][0]["steps"][1]["symbol"] = json!(FROM);
        assert!(
            !serde_json::from_value::<FlowsToolResult>(unrelated)?.is_valid_for_request(&request)
        );
        let unlabeled: FlowsToolResult = serde_json::from_value(json!({
            "from": FROM, "to": TO,
            "flows": [{"steps": [{"symbol": FROM}, {"symbol": TO}]}],
            "total": 1, "page": 1, "pages": 1
        }))?;
        assert!(!unlabeled.is_valid_for_request(&request));
        let reversed: FlowsToolResult = serde_json::from_value(json!({
            "from": FROM, "to": TO,
            "flows": [
                {"steps": [
                    {"symbol": FROM},
                    {"symbol": middle, "kind": "calls"},
                    {"symbol": TO, "kind": "calls"}
                ]},
                {"steps": [{"symbol": FROM}, {"symbol": TO, "kind": "calls"}]}
            ],
            "total": 2, "page": 1, "pages": 1
        }))?;
        assert!(!reversed.is_valid_for_request(&request));
        let mut counted = serde_json::to_value(&answer)?;
        counted["total"] = json!(3);
        assert!(
            !serde_json::from_value::<FlowsToolResult>(counted)?.is_valid_for_request(&request)
        );
        let schema = serde_json::to_value(schemars::schema_for!(FlowsToolParams))?;
        let validator = jsonschema::validator_for(&schema)?;
        assert!(validator.is_valid(&json!({"from": FROM, "to": TO, "max_results": 32})));
        assert!(!validator.is_valid(&json!({"from": FROM, "to": TO, "max_results": 33})));
        assert!(!validator.is_valid(&json!({"from": FROM})));
        Ok(())
    }

    #[test]
    fn callers_with_several_targets_fill_the_pages_of_an_answer_without_a_flow()
    -> Result<(), Box<dyn std::error::Error>> {
        let caller = json!({"symbol": FROM, "calls": 1});
        for (page, pages, listed, valid) in [
            (1, 0, 0, true),
            (1, 0, 2, true),
            (1, 0, 3, false),
            (2, 0, 0, true),
            (2, 0, 1, false),
            (1, 1, 2, false),
            (1, 2, 2, true),
            (1, 2, 1, false),
            (2, 2, 1, true),
            (2, 2, 0, false),
            (3, 2, 0, true),
        ] {
            let request: FlowsToolParams = serde_json::from_value(
                json!({"from": FROM, "to": TO, "max_results": 2, "page": page}),
            )?;
            let answer: FlowsToolResult = serde_json::from_value(json!({
                "from": FROM, "to": TO, "flows": [], "total": 0, "page": page, "pages": pages,
                "several_targets": vec![caller.clone(); listed]
            }))?;
            assert_eq!(
                answer.is_valid_for_request(&request),
                valid,
                "page {page} of {pages} lists {listed}"
            );
        }
        Ok(())
    }

    #[test]
    fn an_answer_without_a_total_lists_a_full_page_and_names_no_pages()
    -> Result<(), Box<dyn std::error::Error>> {
        let request: FlowsToolParams =
            serde_json::from_value(json!({"from": FROM, "to": TO, "max_results": 1}))?;
        let flow = json!({"steps": [{"symbol": FROM}, {"symbol": TO, "kind": "calls"}]});
        let answer = json!({"from": FROM, "to": TO, "flows": [flow], "page": 1});
        let decoded: FlowsToolResult = serde_json::from_value(answer.clone())?;
        assert!(decoded.is_valid_for_request(&request));
        assert_eq!(serde_json::to_value(decoded)?, answer);
        let output = serde_json::to_value(schemars::schema_for!(FlowsToolResult))?;
        assert!(jsonschema::validator_for(&output)?.is_valid(&answer));
        for (field, value) in [
            ("flows", json!([])),
            ("total", json!(1)),
            ("pages", json!(1)),
        ] {
            let mut other = answer.clone();
            other[field] = value;
            assert!(
                !serde_json::from_value::<FlowsToolResult>(other)?.is_valid_for_request(&request),
                "{field}"
            );
        }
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
        let answer = json!({"from":request.from,"to":request.to,
            "flows":[{"steps":[{"symbol":FROM,"source":source,"binding":{"resolver":"selected"}}, {"symbol":TO,"kind":"calls","source":source}]}],
            "total": 6, "page": 2, "pages": 2});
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
            "from": source.from, "to": source.to,
            "flows": [
                {"steps": [{"symbol": from}, {"symbol": from, "kind": "calls"}]},
                {"steps": [
                    {"symbol": from},
                    {"symbol": "rift://symbol/typescript/app#load", "kind": "aliases"},
                    {"symbol": from, "kind": "calls"}
                ]}
            ],
            "total": 2, "page": 1, "pages": 1
        }))?;
        assert!(walked.is_valid_for_request(&source));
        assert!(!walked.is_valid_for_request(&request), "another pair");
        let mut unavailable =
            FlowsToolResult::unavailable(&request, SymbolUnavailableReason::Selection);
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
