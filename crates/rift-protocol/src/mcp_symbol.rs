//! MCP symbol reads.

mod answer;

use std::collections::BTreeSet;

use rift_error::RiftError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::context::ReadContext;
use crate::identity::SymbolAddress;
use crate::read::{MAX_RESULTS_DEFAULT, PAGE_DEFAULT};
use crate::revision::Revision;
use crate::symbol_read::{self, SYMBOL_MAX_RESULTS, SymbolFqdns};

pub use answer::{
    EdgeGroup, SourceEdge, SourceEdges, SymbolEntry, SymbolSourceEntry, SymbolsResult,
};

/// Reads the sources of one symbol, or of a list, in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.4"))]
#[schemars(extend("examples" = [
    {"symbol": "rift://symbol/typescript/app/parser#parse"},
    {"symbol": "rift://symbol/typescript/app/parser#parse", "context": "worktree=agent-a&revision=main"}
]))]
pub struct SymbolsParams {
    /// The worktree, commit or package release to read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("description" = crate::context::CONTEXT_DESCRIPTION))]
    pub context: Option<ReadContext>,
    /// One symbol address, or a list of up to 100.
    pub symbol: SymbolFqdns,
    /// One source of the symbol. Absent, every source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::identity::SourceAddress>,
    /// Any of documentation, edges, preview. The default is all three.
    #[serde(
        default,
        deserialize_with = "deserialize_include",
        skip_serializing_if = "Option::is_none"
    )]
    #[schemars(schema_with = "include_schema")]
    pub include: Option<BTreeSet<SymbolInclude>>,
    /// Page of the answer. Starts at 1.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Entries per page.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = SYMBOL_MAX_RESULTS))]
    pub max_results: u64,
}

/// A part of each source that `symbols` adds to its address.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SymbolInclude {
    /// The doc comment of the source.
    Documentation,
    /// The nearest edges of the source in each direction, with their totals.
    Edges,
    /// The first lines of the source's code.
    Preview,
}

impl SymbolInclude {
    /// Every part, the default of `include`.
    pub const ALL: [Self; 3] = [Self::Documentation, Self::Edges, Self::Preview];
}

/// Reads `include` as a list of distinct parts; `null` and an omitted list select all three.
fn deserialize_include<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<BTreeSet<SymbolInclude>>, D::Error> {
    let Some(entries) = Option::<Vec<SymbolInclude>>::deserialize(deserializer)? else {
        return Ok(None);
    };
    let count = entries.len();
    let selected: BTreeSet<_> = entries.into_iter().collect();
    if selected.len() != count {
        return Err(serde::de::Error::custom("include entries must be distinct"));
    }
    Ok(Some(selected))
}

fn include_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut schema = crate::mcp_projection::optional_set_schema::<SymbolInclude>(generator);
    schema.insert(
        "default".to_owned(),
        serde_json::json!(["documentation", "edges", "preview"]),
    );
    schema
}

impl SymbolsParams {
    /// The candidate read this call selects: the namespace of its context, and the release of
    /// its package or `commit`, the commit its `revision` names, resolved by the caller.
    ///
    /// # Errors
    /// Returns the refusal of [`crate::identity::candidate_context`].
    pub fn request(&self, commit: Option<Revision>) -> Result<SymbolsRequest, RiftError> {
        let (context, release) = crate::identity::candidate_context(self.context.as_ref())?;
        let revision = release.or(commit);
        let include = if self.includes(SymbolInclude::Documentation) {
            BTreeSet::from([symbol_read::SymbolSourceInclude::Documentation])
        } else {
            BTreeSet::new()
        };
        Ok(SymbolsRequest {
            context,
            fqdn: self.symbol.clone(),
            revision,
            source: self.source.clone(),
            binding: None,
            include,
            page: self.page,
            max_results: self.max_results,
        })
    }

    /// Whether the answer shows `part` of each source.
    #[must_use]
    pub fn includes(&self, part: SymbolInclude) -> bool {
        self.include
            .as_ref()
            .is_none_or(|include| include.contains(&part))
    }
}

/// Reads independent candidates for each public symbol address in request order, at one
/// namespace and revision: the request of the global API and of a resolved `symbols` call.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "SymbolsParams")]
#[schemars(extend("rift:since" = "v0.0.4"))]
#[schemars(extend("examples" = [
    {"fqdn": "rift://symbol/typescript/app/parser#parse"},
    {"fqdn": "rift://symbol/typescript/app/parser#parse", "include": ["signatures", "documentation"]}
]))]
pub struct SymbolsRequest {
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
    /// Selects contributions before candidate grouping and result bounds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::identity::SourceAddress>,
    /// Complete resolver binding. Partial bindings do not match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<symbol_read::SymbolBinding>,
    /// Metadata requested beside each source, including sources without bytes.
    #[serde(
        default,
        deserialize_with = "crate::mcp_projection::deserialize_set",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    #[schemars(
        schema_with = "crate::mcp_projection::optional_set_schema::<symbol_read::SymbolSourceInclude>"
    )]
    pub include: BTreeSet<symbol_read::SymbolSourceInclude>,
    /// One-based source page after selection.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Sources per page, at most 10,000.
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

impl SymbolsRequest {
    /// Selects one address without changing its source, binding or metadata request.
    #[must_use]
    pub fn candidate(&self, fqdn: &SymbolAddress) -> symbol_read::SymbolCandidatesParams {
        symbol_read::SymbolCandidatesParams {
            fqdn: fqdn.clone(),
            revision: self.revision.clone(),
            source: self.source.clone(),
            binding: self.binding.clone(),
            include: self.include.clone(),
            page: self.page,
            max_results: self.max_results,
        }
    }
}

/// Candidate results in the same order as the requested public addresses: the answer of the
/// global API, and the server's own read before [`SymbolsResult`] presents it.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "SymbolsResult")]
#[schemars(extend("examples" = [
    {"revision":"aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":"rift://symbol/typescript/app/parser#parse","candidates":[{"symbol":{"fqdn":"rift://symbol/typescript/app/parser#parse","name":"parse","kind":"function"},"sources":[{"uri":"rift://source?namespace=local&project=local&worktree=local&path=parser.ts#0-24","language":"typescript","origin":{"location":"project","source_kind":"authored"}}]}],"pagination":{"page":1,"pages":1,"max_results":10,"total":1}}]},
    {"revision":"aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":"rift://symbol/typescript/app/parser#absent","candidates":[],"pagination":{"page":1,"pages":0,"max_results":10,"total":0}}]},
]))]
pub struct SymbolCandidateReads {
    /// What the answer read, as its context line names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<crate::context::AnswerContext>,
    /// Publication shared by every candidate and absence in this result.
    pub revision: Revision,
    /// Candidates for each requested address.
    #[schemars(length(min = 1, max = symbol_read::SYMBOL_FQDNS_MAX))]
    pub symbols: Vec<symbol_read::SymbolCandidatesResult>,
    /// Read conditions recorded in the server log.
    #[serde(skip)]
    pub warnings: Vec<crate::read::ReadWarning>,
}

impl SymbolCandidateReads {
    /// Checks that every result answers its requested public address.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &SymbolsRequest) -> bool {
        request
            .revision
            .as_ref()
            .is_none_or(|selected| match selected.point() {
                crate::revision::RevisionPoint::Reference(_) => matches!(
                    self.revision.point(),
                    crate::revision::RevisionPoint::Commit(_)
                ),
                _ => selected == &self.revision,
            })
            && self.symbols.len() == request.fqdn.as_slice().len()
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

    fn request() -> SymbolsRequest {
        serde_json::from_value(json!({"fqdn":"rift://symbol/typescript/app#parse"}))
            .expect("public request")
    }

    #[test]
    fn metadata_sets_are_explicit_and_strict() {
        let plain = request();
        assert!(plain.include.is_empty());
        let selected: SymbolsRequest = serde_json::from_value(
            json!({"fqdn":plain.fqdn,"include":["signatures","documentation"]}),
        )
        .expect("metadata selection");
        assert_eq!(selected.include.len(), 2);
        for extra in [
            json!({"include":["history"]}),
            json!({"include":["source"]}),
            json!({"include":["signatures","signatures"]}),
            json!({"exclude":["documentation"]}),
            json!({"registry":"crates.io"}),
        ] {
            let mut value = serde_json::to_value(&plain).expect("wire request");
            value
                .as_object_mut()
                .expect("request object")
                .extend(extra.as_object().expect("extra field").clone());
            assert!(serde_json::from_value::<SymbolsRequest>(value).is_err());
        }
    }

    #[test]
    fn one_id_and_a_one_element_list_are_the_same_request() {
        let one = request();
        let listed: SymbolsRequest =
            serde_json::from_value(json!({"fqdn":[one.fqdn.as_slice()[0]]}))
                .expect("one-element list");
        assert_eq!(one, listed);
        assert_eq!(
            serde_json::to_value(&listed).expect("list wire")["fqdn"],
            json!(one.fqdn.as_slice()[0])
        );
        let id = one.fqdn.as_slice()[0].clone();
        assert!(SymbolFqdns::new(Vec::new()).is_err());
        assert!(SymbolFqdns::new(vec![id.clone(), id.clone()]).is_err());
        assert!(SymbolFqdns::new(vec![id; symbol_read::SYMBOL_FQDNS_MAX + 1]).is_err());
    }

    #[test]
    fn candidate_results_keep_full_binding_source_language_and_fileless_metadata() {
        let value = json!({"revision":"aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":"rift://symbol/typescript/app#parse",
            "candidates":[{"symbol":{"fqdn":"rift://symbol/typescript/app#parse","name":"parse","kind":"function"},
                "binding":{"module":"reader","graph":"complete"},"sources":[{
                    "uri":"rift://source?namespace=stdlib&runtime=typescript&revision=5.9&key=parse",
                    "language":"typescript:tsx","origin":{"source_kind":"synthetic"},
                    "signatures":[{"display":"parse(input: string)","language":"typescript:tsx"}],
                    "documentation":[{"format":"markdown","text":"Parses input."}]}]}],
            "pagination":{"page":1,"pages":1,"max_results":10,"total":1}}]});
        let answer: SymbolCandidateReads =
            serde_json::from_value(value.clone()).expect("fileless candidate");
        assert_eq!(
            serde_json::to_value(&answer).expect("candidate wire"),
            value
        );
        let mut selected = request();
        selected.include = [
            symbol_read::SymbolSourceInclude::Signatures,
            symbol_read::SymbolSourceInclude::Documentation,
        ]
        .into();
        selected.binding = Some(
            serde_json::from_value(json!({"module":"reader","graph":"complete"}))
                .expect("complete binding"),
        );
        selected.source = Some(
            crate::identity::SourceAddress::parse(
                "rift://source?namespace=stdlib&runtime=typescript&revision=5.9&key=parse",
            )
            .expect("origin"),
        );
        assert!(answer.is_valid_for_request(&selected));
        selected.binding =
            Some(serde_json::from_value(json!({"module":"reader"})).expect("partial binding"));
        assert!(!answer.is_valid_for_request(&selected));
        selected.binding = None;
        selected.source = Some(
            crate::identity::SourceAddress::parse(
                "rift://source?namespace=stdlib&runtime=typescript&revision=5.8&key=parse",
            )
            .expect("conflicting origin"),
        );
        assert!(!answer.is_valid_for_request(&selected));
        selected.source = None;
        selected.include.clear();
        assert!(!answer.is_valid_for_request(&selected));
    }

    #[test]
    fn empty_candidates_keep_the_requested_address() {
        let request = request();
        {
            let value = json!({"revision":"aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":request.fqdn,"candidates":[],"pagination":{"page":1,"pages":0,"max_results":10,"total":0}}]});
            let result: SymbolCandidateReads =
                serde_json::from_value(value.clone()).expect("typed result");
            assert!(result.is_valid_for_request(&request));
            assert_eq!(serde_json::to_value(&result).expect("result wire"), value);
        }
    }

    #[test]
    fn absence_keeps_publication_selection_and_resolves_git_references() {
        let mut request = request();
        let mut answer: SymbolCandidateReads = serde_json::from_value(json!({
            "revision":"aaaaaaaaaaaaaaaa.1",
            "symbols":[{"fqdn":request.fqdn,"candidates":[],
                "pagination":{"page":1,"pages":0,"max_results":10,"total":0}}]
        }))
        .expect("absence at one publication");
        request.revision = Some(answer.revision.clone());
        assert!(answer.is_valid_for_request(&request));
        request.revision =
            Some(Revision::parse("aaaaaaaaaaaaaaaa.2").expect("another publication"));
        assert!(!answer.is_valid_for_request(&request));
        request.revision = Some(Revision::parse("HEAD").expect("reference"));
        assert!(!answer.is_valid_for_request(&request));
        answer.revision =
            Revision::parse("0123456789abcdef0123456789abcdef01234567").expect("resolved commit");
        assert!(answer.is_valid_for_request(&request));
        request.revision = Some(answer.revision.clone());
        assert!(answer.is_valid_for_request(&request));
        request.revision = Some(
            Revision::parse("1123456789abcdef0123456789abcdef01234567").expect("another commit"),
        );
        assert!(!answer.is_valid_for_request(&request));
    }

    #[test]
    fn tool_arguments_take_symbol_context_and_pages() {
        let plain: SymbolsParams =
            serde_json::from_value(json!({"symbol":"rift://symbol/typescript/app#parse"}))
                .expect("symbol alone");
        assert_eq!((plain.page, plain.max_results), (1, 10));
        let read = plain.request(None).expect("default context");
        assert!(read.context.is_local());
        assert_eq!(read.revision, None);
        assert_eq!(read.fqdn, plain.symbol);
        let selected: SymbolsParams = serde_json::from_value(json!({
            "symbol":["rift://symbol/typescript/app#parse","rift://symbol/typescript/app#load"],
            "context":"worktree=agent-a&revision=HEAD^2&profile=docs",
            "include":["documentation"],"page":2,"max_results":5
        }))
        .expect("every argument");
        let commit = Revision::commit(&"a".repeat(40)).expect("commit");
        let read = selected
            .request(Some(commit.clone()))
            .expect("context selection");
        assert_eq!(read.fqdn.as_slice().len(), 2);
        assert_eq!(read.revision, Some(commit));
        assert_eq!(
            read.context,
            crate::identity::SymbolNamespace::ProfileLocal {
                name: "docs".to_owned()
            }
        );
        assert_eq!((read.page, read.max_results), (2, 5));
    }

    #[test]
    fn a_package_context_reads_that_release_of_the_dependency() {
        let params: SymbolsParams = serde_json::from_value(json!({
            "symbol":"rift://symbol/rust/serde#Serialize",
            "context":"package=pkg:cargo/serde@1.0.228"
        }))
        .expect("package context");
        let read = params.request(None).expect("package selection");
        let owner = crate::identity::SymbolNamespace::Package {
            manager: "cargo".to_owned(),
            registry: "crates.io".to_owned(),
            name: "serde".to_owned(),
        };
        assert_eq!(
            read.revision,
            Some(Revision::release(&owner, "1.0.228").expect("release"))
        );
        assert_eq!(read.context, owner);
    }
}
