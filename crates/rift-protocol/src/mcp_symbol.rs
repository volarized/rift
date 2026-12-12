//! MCP symbol candidate reads.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::SymbolAddress;
use crate::read::{MAX_RESULTS_DEFAULT, PAGE_DEFAULT};
use crate::revision::Revision;
use crate::symbol_read::{self, SYMBOL_MAX_RESULTS};

/// One symbol FQDN or a list of distinct symbol FQDNs, at most [`symbol_read::SYMBOL_FQDNS_MAX`]. A single FQDN
/// and a one-element list name the same request; it serializes as the single FQDN.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymbolAddresses(Vec<SymbolAddress>);

impl SymbolAddresses {
    /// Selects one symbol.
    #[must_use]
    pub fn one(fqdn: SymbolAddress) -> Self {
        Self(vec![fqdn])
    }

    /// Selects every FQDN of `fqdns`, in order.
    ///
    /// # Errors
    ///
    /// Returns the [`symbol_read::SymbolFqdnsViolation`] `fqdns` breaks.
    pub fn new(fqdns: Vec<SymbolAddress>) -> Result<Self, symbol_read::SymbolFqdnsViolation> {
        if fqdns.is_empty() {
            return Err(symbol_read::SymbolFqdnsViolation::Empty);
        }
        if fqdns.len() > symbol_read::SYMBOL_FQDNS_MAX {
            return Err(symbol_read::SymbolFqdnsViolation::TooMany);
        }
        let distinct = fqdns.iter().collect::<std::collections::BTreeSet<_>>();
        if distinct.len() != fqdns.len() {
            return Err(symbol_read::SymbolFqdnsViolation::Repeated);
        }
        Ok(Self(fqdns))
    }

    /// The selected FQDNs in request order.
    #[must_use]
    pub fn as_slice(&self) -> &[SymbolAddress] {
        &self.0
    }

    /// The selected FQDNs in request order.
    pub fn iter(&self) -> std::slice::Iter<'_, SymbolAddress> {
        self.0.iter()
    }
}

impl<'a> IntoIterator for &'a SymbolAddresses {
    type Item = &'a SymbolAddress;
    type IntoIter = std::slice::Iter<'a, SymbolAddress>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl Serialize for SymbolAddresses {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => one.serialize(serializer),
            many => many.serialize(serializer),
        }
    }
}

/// One canonical symbol FQDN inside a list.
struct ListedSymbolAddress(SymbolAddress);

impl<'de> Deserialize<'de> for ListedSymbolAddress {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = ListedSymbolAddress;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a symbol FQDN")
            }

            fn visit_str<E: serde::de::Error>(self, fqdn: &str) -> Result<ListedSymbolAddress, E> {
                SymbolAddress::parse(fqdn)
                    .map(ListedSymbolAddress)
                    .map_err(E::custom)
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

impl<'de> Deserialize<'de> for SymbolAddresses {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = SymbolAddresses;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a symbol FQDN or a list of distinct symbol FQDNs")
            }

            fn visit_str<E: serde::de::Error>(self, fqdn: &str) -> Result<SymbolAddresses, E> {
                SymbolAddress::parse(fqdn)
                    .map(SymbolAddresses::one)
                    .map_err(E::custom)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut listed: A,
            ) -> Result<SymbolAddresses, A::Error> {
                let mut fqdns = Vec::new();
                while let Some(ListedSymbolAddress(fqdn)) = listed.next_element()? {
                    if fqdns.len() == symbol_read::SYMBOL_FQDNS_MAX {
                        return Err(serde::de::Error::custom(
                            symbol_read::SymbolFqdnsViolation::TooMany,
                        ));
                    }
                    fqdns.push(fqdn);
                }
                SymbolAddresses::new(fqdns).map_err(serde::de::Error::custom)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl JsonSchema for SymbolAddresses {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SymbolAddresses".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let fqdn = generator.subschema_for::<SymbolAddress>();
        schemars::json_schema!({
            "oneOf": [
                fqdn,
                {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": symbol_read::SYMBOL_FQDNS_MAX,
                    "uniqueItems": true,
                    "items": fqdn
                }
            ]
        })
    }
}

/// Reads independent candidates for each public symbol address in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.4"))]
#[schemars(extend("examples" = [
    {"fqdn": "rift://symbol/typescript/app/parser#parse"},
    {"fqdn": "rift://symbol/typescript/app/parser#parse", "include": ["signatures", "documentation"]}
]))]
pub struct SymbolsParams {
    /// Public symbol address, or a bounded list of distinct addresses.
    pub fqdn: SymbolAddresses,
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
    /// One-based candidate page after selection.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Candidates per page, at most 10,000.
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
    {"revision":"rift://revision/tree/aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":"rift://symbol/typescript/app/parser#parse","outcome":"unavailable","reason":"insufficient_coverage"}]}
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
        assert!(SymbolAddresses::new(Vec::new()).is_err());
        assert!(SymbolAddresses::new(vec![id.clone(), id.clone()]).is_err());
        assert!(SymbolAddresses::new(vec![id; symbol_read::SYMBOL_FQDNS_MAX + 1]).is_err());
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
            json!({"revision":"rift://revision/tree/aaaaaaaaaaaaaaaa.1","symbols":[{"fqdn":request.fqdn,"outcome":"unavailable","reason":"insufficient_coverage"}]}),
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
