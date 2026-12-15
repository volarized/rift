//! MCP symbol candidate reads.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::SymbolAddress;
use crate::read::{MAX_RESULTS_DEFAULT, PAGE_DEFAULT};
use crate::revision::Revision;
use crate::symbol_read::{self, SYMBOL_MAX_RESULTS, SymbolFqdns};

/// Reads independent candidates for each public symbol address in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.4"))]
#[schemars(extend("examples" = [
    {"fqdn": "rift://symbol/typescript/app/parser#parse"},
    {"fqdn": "rift://symbol/typescript/app/parser#parse", "include": ["signatures", "documentation"]}
]))]
pub struct SymbolsParams {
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

impl SymbolsParams {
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

/// Candidate results in the same order as the requested public addresses.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [
    {"revision":"rift://revision/tree/aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":"rift://symbol/typescript/app/parser#parse","candidates":[{"symbol":{"fqdn":"rift://symbol/typescript/app/parser#parse","name":"parse","kind":"function"},"sources":[{"uri":"rift://source?namespace=local&project=local&worktree=local&path=parser.ts#0-24","language":"typescript","origin":{"location":"project","source_kind":"authored"}}]}],"pagination":{"page":1,"pages":1,"max_results":10,"total":1}}]},
    {"revision":"rift://revision/tree/aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":"rift://symbol/typescript/app/parser#absent","candidates":[],"pagination":{"page":1,"pages":0,"max_results":10,"total":0}}]},
    {"revision":"rift://revision/tree/aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":"rift://symbol/typescript/app/parser#parse","outcome":"unavailable","reason":"no_results_found"}]}
]))]
pub struct SymbolsResult {
    /// Publication shared by every candidate and absence in this result.
    pub revision: Revision,
    /// Candidates or a typed unavailable result for each requested address.
    #[schemars(length(min = 1, max = symbol_read::SYMBOL_FQDNS_MAX))]
    pub symbols: Vec<symbol_read::SymbolCandidatesResult>,
    /// Read conditions recorded in the server log.
    #[serde(skip)]
    pub warnings: Vec<crate::read::ReadWarning>,
}

impl SymbolsResult {
    /// Checks that every result answers its requested public address.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &SymbolsParams) -> bool {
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

    fn request() -> SymbolsParams {
        serde_json::from_value(json!({"fqdn":"rift://symbol/typescript/app#parse"}))
            .expect("public request")
    }

    #[test]
    fn metadata_sets_are_explicit_and_strict() {
        let plain = request();
        assert!(plain.include.is_empty());
        let selected: SymbolsParams = serde_json::from_value(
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
            assert!(serde_json::from_value::<SymbolsParams>(value).is_err());
        }
    }

    #[test]
    fn one_id_and_a_one_element_list_are_the_same_request() {
        let one = request();
        let listed: SymbolsParams =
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
        let value = json!({"revision":"rift://revision/tree/aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":"rift://symbol/typescript/app#parse",
            "candidates":[{"symbol":{"fqdn":"rift://symbol/typescript/app#parse","name":"parse","kind":"function"},
                "binding":{"module":"reader","graph":"complete"},"sources":[{
                    "uri":"rift://source?namespace=stdlib&runtime=typescript&revision=5.9&key=parse",
                    "language":"typescript:tsx","origin":{"source_kind":"synthetic"},
                    "signatures":[{"display":"parse(input: string)","language":"typescript:tsx"}],
                    "documentation":[{"format":"markdown","text":"Parses input."}]}]}],
            "pagination":{"page":1,"pages":1,"max_results":10,"total":1}}]});
        let answer: SymbolsResult =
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
    fn empty_candidates_and_unavailable_have_distinct_results() {
        let request = request();
        for value in [
            json!({"revision":"rift://revision/tree/aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":request.fqdn,"candidates":[],"pagination":{"page":1,"pages":0,"max_results":10,"total":0}}]}),
            json!({"revision":"rift://revision/tree/aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":request.fqdn,"outcome":"unavailable","reason":"no_results_found"}]}),
        ] {
            let result: SymbolsResult =
                serde_json::from_value(value.clone()).expect("typed result");
            assert!(result.is_valid_for_request(&request));
            assert_eq!(serde_json::to_value(&result).expect("result wire"), value);
        }
    }

    #[test]
    fn absence_keeps_publication_selection_and_resolves_git_references() {
        let mut request = request();
        let mut answer: SymbolsResult = serde_json::from_value(json!({
            "revision":"rift://revision/tree/aaaaaaaaaaaaaaaa.1",
            "symbols":[{"fqdn":request.fqdn,"candidates":[],
                "pagination":{"page":1,"pages":0,"max_results":10,"total":0}}]
        }))
        .expect("absence at one publication");
        request.revision = Some(answer.revision.clone());
        assert!(answer.is_valid_for_request(&request));
        request.revision = Some(
            Revision::parse("rift://revision/tree/aaaaaaaaaaaaaaaa.2")
                .expect("another publication"),
        );
        assert!(!answer.is_valid_for_request(&request));
        request.revision = Some(Revision::parse("rift://revision/git/HEAD").expect("reference"));
        assert!(!answer.is_valid_for_request(&request));
        answer.revision =
            Revision::parse("rift://revision/git/0123456789abcdef0123456789abcdef01234567")
                .expect("resolved commit");
        assert!(answer.is_valid_for_request(&request));
        request.revision = Some(answer.revision.clone());
        assert!(answer.is_valid_for_request(&request));
        request.revision = Some(
            Revision::parse("rift://revision/git/1123456789abcdef0123456789abcdef01234567")
                .expect("another commit"),
        );
        assert!(!answer.is_valid_for_request(&request));
    }
}
