//! Candidate selection and source metadata for exact symbol reads.

use std::collections::{BTreeMap, BTreeSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    identity::{SourceAddress, SymbolAddress},
    read::{Documentation, ExactKind, Language, Pagination, Signature, SymbolKind, SymbolOrigin},
};

use super::{SYMBOL_MAX_RESULTS, SymbolUnavailableReason};

/// Most resolver facts in one candidate binding.
pub const SYMBOL_BINDING_FACTS_MAX: usize = 64;
/// Most encoded bytes in one candidate binding.
pub const SYMBOL_BINDING_BYTES_MAX: usize = 65_536;
/// Most selected contributions admitted before candidate paging.
pub const SYMBOL_SOURCES_MAX: usize = 10_000;

/// Complete resolver facts distinguishing candidates that can share source bytes.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(
    try_from = "BTreeMap<String, String>",
    into = "BTreeMap<String, String>"
)]
pub struct SymbolBinding(BTreeMap<String, String>);

impl SymbolBinding {
    /// Accepts bounded, nonempty resolver fact names and values.
    ///
    /// # Errors
    /// Refuses excessive counts, encoded bytes, empty values or control characters.
    pub fn new(facts: BTreeMap<String, String>) -> Result<Self, &'static str> {
        let valid = facts.len() <= SYMBOL_BINDING_FACTS_MAX
            && facts.iter().all(|(key, value)| {
                [key, value]
                    .iter()
                    .all(|value| !value.is_empty() && !value.chars().any(char::is_control))
            });
        let bytes = crate::message::encode_bounded(&facts, SYMBOL_BINDING_BYTES_MAX)
            .map_err(|_| "invalid candidate binding")?;
        if !valid || bytes.len() > SYMBOL_BINDING_BYTES_MAX {
            return Err("candidate binding exceeds its count or byte bound, or has invalid facts");
        }
        Ok(Self(facts))
    }

    /// Complete resolver facts, compared together when selecting a candidate.
    #[must_use]
    pub const fn facts(&self) -> &BTreeMap<String, String> {
        &self.0
    }

    /// Whether no additional resolver facts distinguish this candidate.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl TryFrom<BTreeMap<String, String>> for SymbolBinding {
    type Error = &'static str;
    fn try_from(value: BTreeMap<String, String>) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<SymbolBinding> for BTreeMap<String, String> {
    fn from(value: SymbolBinding) -> Self {
        value.0
    }
}

impl JsonSchema for SymbolBinding {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SymbolBinding".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let mut schema = <BTreeMap<String, String>>::json_schema(generator);
        crate::schema::restrict_symbol_binding(&mut schema);
        schema
    }
}

/// Source metadata included by an exact symbol read.
#[derive(
    Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, JsonSchema, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SymbolSourceInclude {
    /// Callable forms supplied by each selected source.
    Signatures,
    /// Documentation supplied by each selected source, including fileless sources.
    Documentation,
}

/// Selects contributions before grouping, result bounds and candidate paging.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolCandidatesParams {
    /// Public language-qualified symbol address.
    pub fqdn: SymbolAddress,
    /// Selected commit, release or served tree. Omitted reads the current publication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<crate::revision::Revision>,
    /// Selects one source or every contribution in one file when its range is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceAddress>,
    /// Complete binding returned by a previous candidate read. Partial bindings do not match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<SymbolBinding>,
    /// Source metadata to include. Omitted requests addresses and language alone.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub include: BTreeSet<SymbolSourceInclude>,
    /// Candidate count per page, at most 10,000.
    #[serde(default = "super::default_max_results")]
    #[schemars(range(min = 1_u64, max = SYMBOL_MAX_RESULTS))]
    pub max_results: u64,
    /// One-based candidate page. Selection and bounds precede paging.
    #[serde(default = "super::default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
}

impl SymbolCandidatesParams {
    /// Whether this source agrees with every explicit source selector and optional range.
    #[must_use]
    pub fn accepts_source(&self, source: &SourceAddress) -> bool {
        self.source_matches(source, false)
    }

    fn source_matches(&self, source: &SourceAddress, resolved_reference: bool) -> bool {
        self.source.as_ref().is_none_or(|selected| {
            selected.namespace() == source.namespace()
                && selected.target() == source.target()
                && [
                    "project",
                    "worktree",
                    "submodule",
                    "profile",
                    "revision",
                    "cached",
                    "registry",
                    "package",
                    "artifact",
                    "runtime",
                    "host",
                    "repository",
                ]
                .iter()
                .all(|key| {
                    selected.selector(key).is_none_or(|value| {
                        source.selector(key) == Some(value)
                            || (resolved_reference
                                && *key == "revision"
                                && selected.namespace() == crate::identity::SourceNamespace::Local
                                && crate::revision::Revision::parse(&format!(
                                    "rift://revision/git/{value}"
                                ))
                                .is_ok_and(|revision| {
                                    matches!(
                                        revision.point(),
                                        crate::revision::RevisionPoint::Reference(_)
                                    )
                                })
                                && source.selector(key).is_some_and(|commit| {
                                    crate::revision::Revision::commit(commit).is_ok()
                                }))
                    })
                })
                && selected
                    .range()
                    .is_none_or(|range| source.range() == Some(range))
        })
    }
}

/// Logical fields of one independent candidate.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateSymbol {
    /// Public address shared by this read's candidates.
    pub fqdn: SymbolAddress,
    /// Provider-established display name.
    pub name: String,
    /// Provider-established declaration kind.
    pub kind: ExactKind,
    /// Portable symbol categories supplied by the provider.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<SymbolKind>,
}

/// One contribution's origin, language and requested metadata, independent of byte availability.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolSource {
    /// Exact source range or provider-established fileless origin.
    pub uri: SourceAddress,
    /// Source language, including its dialect when present.
    pub language: Language,
    /// Established source owner and source kind.
    pub origin: SymbolOrigin,
    /// Requested callable forms in their authored syntax languages.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<Signature>,
    /// Requested documentation in its authored markup.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub documentation: Vec<Documentation>,
}

/// Language-established contributions belonging to one independent candidate.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolCandidate {
    /// Logical fields of this candidate.
    pub symbol: CandidateSymbol,
    /// Complete resolver facts when the source addresses alone do not select this candidate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<SymbolBinding>,
    /// Selected contributions, including metadata for fileless origins.
    #[schemars(length(max = SYMBOL_SOURCES_MAX))]
    pub sources: Vec<SymbolSource>,
}

/// What found candidates prove about the other candidates of their address.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolCandidatesCoverage {
    /// Some declarations of this address's language lack identity, so other candidates
    /// may exist. The listed candidates stand.
    Incomplete,
}

/// Candidates, proven absence, or explicit selection unavailability.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum SymbolCandidatesResult {
    /// Presence or absence could not be established for the requested selection.
    Unavailable {
        /// Requested public symbol address.
        fqdn: SymbolAddress,
        /// Typed selection, coverage or result-bound failure.
        reason: SymbolUnavailableReason,
    },
    /// The selection is established. Empty candidates prove absence only on the first page.
    #[serde(untagged)]
    Candidates {
        /// Requested public symbol address.
        fqdn: SymbolAddress,
        /// Independent candidates in deterministic order.
        #[schemars(length(max = SYMBOL_MAX_RESULTS))]
        candidates: Vec<SymbolCandidate>,
        /// Candidate page and total after source and full binding selection.
        pagination: Pagination,
        /// Present when other candidates may exist beside those found; absent when the
        /// listed candidates are all of them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        coverage: Option<SymbolCandidatesCoverage>,
    },
}

impl SymbolCandidatesResult {
    /// Checks the selected address, complete binding, source metadata and candidate page.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &SymbolCandidatesParams) -> bool {
        match self {
            Self::Unavailable { fqdn, .. } => fqdn == &request.fqdn,
            Self::Candidates {
                fqdn,
                candidates,
                pagination,
                coverage,
            } => {
                fqdn == &request.fqdn
                    && (coverage.is_none() || pagination.total > 0)
                    && request.page > 0
                    && (1..=SYMBOL_MAX_RESULTS).contains(&request.max_results)
                    && pagination
                        == &Pagination::new(request.page, request.max_results, pagination.total)
                    && u64::try_from(candidates.len()).ok()
                        == Some(
                            pagination
                                .total
                                .saturating_sub(
                                    u64::try_from(pagination.offset()).unwrap_or(u64::MAX),
                                )
                                .min(request.max_results),
                        )
                    && candidates.iter().all(|candidate| {
                        candidate.symbol.fqdn == request.fqdn
                            && request.binding.as_ref().is_none_or(|binding| {
                                candidate
                                    .binding
                                    .as_ref()
                                    .unwrap_or(&SymbolBinding::default())
                                    == binding
                            })
                            && !candidate.sources.is_empty()
                            && candidate.sources.len() <= SYMBOL_SOURCES_MAX
                            && candidate.sources.iter().all(|source| {
                                request.source_matches(&source.uri, true)
                                    && (request.include.contains(&SymbolSourceInclude::Signatures)
                                        || source.signatures.is_empty())
                                    && (request
                                        .include
                                        .contains(&SymbolSourceInclude::Documentation)
                                        || source.documentation.is_empty())
                            })
                    })
            }
        }
    }

    /// Builds an unavailable answer without presenting a failed selection as absence.
    #[must_use]
    pub fn unavailable(request: &SymbolCandidatesParams, reason: SymbolUnavailableReason) -> Self {
        Self::Unavailable {
            fqdn: request.fqdn.clone(),
            reason,
        }
    }
}

impl get_size2::GetSize for SymbolBinding {
    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        crate::retained_map_material(
            &self.0,
            tracker,
            get_size2::GetSize::get_heap_size_with_tracker,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_and_unavailable_have_distinct_strict_wire_shapes() {
        let schema = serde_json::to_value(schemars::schema_for!(SymbolCandidatesResult))
            .expect("candidate schema");
        let validator = jsonschema::validator_for(&schema).expect("candidate validator");
        let address = "rift://symbol/typescript/app#parse";
        for value in [
            serde_json::json!({"fqdn":address,"candidates":[],"pagination":{"page":1,"pages":0,"max_results":10,"total":0}}),
            serde_json::json!({"fqdn":address,"outcome":"unavailable","reason":"selection"}),
            serde_json::json!({"fqdn":address,"candidates":[],"pagination":{"page":2,"pages":1,"max_results":10,"total":1},"coverage":"incomplete"}),
        ] {
            assert!(validator.is_valid(&value), "{value}");
            let decoded: SymbolCandidatesResult =
                serde_json::from_value(value.clone()).expect("strict candidate result");
            assert_eq!(serde_json::to_value(decoded).expect("wire result"), value);
        }
        let mixed = serde_json::json!({"fqdn":address,"candidates":[],"pagination":{"page":1,"pages":0,"max_results":10,"total":0},"outcome":"unavailable","reason":"selection"});
        assert!(!validator.is_valid(&mixed));
        assert!(serde_json::from_value::<SymbolCandidatesResult>(mixed).is_err());
    }

    #[test]
    fn incomplete_coverage_accompanies_found_candidates_only() {
        let request: SymbolCandidatesParams = serde_json::from_value(
            serde_json::json!({"fqdn":"rift://symbol/typescript/app#parse","page":2}),
        )
        .expect("request");
        let answer = |total| SymbolCandidatesResult::Candidates {
            fqdn: request.fqdn.clone(),
            candidates: Vec::new(),
            pagination: Pagination::new(2, request.max_results, total),
            coverage: Some(SymbolCandidatesCoverage::Incomplete),
        };
        assert!(answer(1).is_valid_for_request(&request));
        assert!(!answer(0).is_valid_for_request(&request));
    }

    #[test]
    fn full_binding_validation_enforces_count_bytes_and_nonempty_facts() {
        let facts = (0..SYMBOL_BINDING_FACTS_MAX)
            .map(|index| (format!("input{index}"), "selected".into()))
            .collect::<BTreeMap<_, _>>();
        let accepted = SymbolBinding::new(facts.clone()).expect("exact count");
        let json = serde_json::to_value(&accepted).expect("wire binding");
        assert_eq!(
            serde_json::from_value::<SymbolBinding>(json).expect("binding round trip"),
            accepted
        );
        let mut excessive = facts;
        excessive.insert("extra".into(), "value".into());
        assert!(SymbolBinding::new(excessive).is_err());
        for (key, value) in [("", "value"), ("key", ""), ("key", "line\nfeed")] {
            assert!(SymbolBinding::new(BTreeMap::from([(key.into(), value.into())])).is_err());
        }
        assert!(
            SymbolBinding::new(BTreeMap::from([(
                "key".into(),
                "x".repeat(SYMBOL_BINDING_BYTES_MAX)
            )]))
            .is_err()
        );
        let schema = schemars::schema_for!(SymbolBinding);
        assert_eq!(schema.as_value()["maxProperties"], SYMBOL_BINDING_FACTS_MAX);
    }
}
