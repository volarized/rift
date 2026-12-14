//! The MCP request and result of exact symbol reads: one symbol or a list.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::documentation::DocumentationContext;
use crate::identity::{KnownRegistry, Registry, SymbolAddress};
use crate::read::{
    ExactKind, MAX_RESULTS_DEFAULT, PAGE_DEFAULT, PAGE_LIMIT_MAX, Pagination, ProjectPath,
    ReadWarning, SourceAddress, SourceExcerpt, Symbol, SymbolHistory, SymbolInclude,
    TraversalDirection,
};
use crate::revision::Revision;
use crate::symbol_read::{
    self, SYMBOL_MAX_RESULTS, SymbolAlternative, SymbolFqdns, SymbolUnavailableReason,
};

/// Optional sections of an exact symbol read.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SymbolSection {
    /// Attached documentation and references to the selected symbol.
    Documentation,
    /// Exact source of the returned declarations.
    Source,
    /// Commit or release history for the selected symbol.
    History,
}

/// Reads one exact logical symbol, or each of a list, at a selected revision.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.4"))]
#[schemars(extend("examples" = [
    {"fqdn": "rift://symbol/rust/app/parser#parse"},
    {"fqdn": "rift://symbol/rust/app/parser#parse", "include": ["history"], "exclude": ["source"]},
    {"fqdn": ["rift://symbol/rust/app/parser#parse", "rift://symbol/rust/app/parser#Parser"]}
]))]
pub struct SymbolsParams {
    /// Source owner selected for this read. Omitted selects the served project.
    #[serde(default)]
    pub context: crate::identity::SymbolNamespace,

    /// Canonical symbol address, or a list of distinct addresses. The answer holds one
    /// entry per address, in request order.
    pub fqdn: SymbolFqdns,
    /// Selects the defining registry of a package symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<KnownRegistry>,
    /// Sections to add to the default `documentation` and `source` selections. The `edges`
    /// tool reads a symbol's edges.
    #[serde(
        default,
        deserialize_with = "crate::mcp_projection::deserialize_set",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    #[schemars(schema_with = "crate::mcp_projection::optional_set_schema::<SymbolSection>")]
    pub include: BTreeSet<SymbolSection>,
    /// Sections to remove after applying the defaults and `include`.
    #[serde(
        default,
        deserialize_with = "crate::mcp_projection::deserialize_set",
        skip_serializing_if = "BTreeSet::is_empty"
    )]
    #[schemars(schema_with = "crate::mcp_projection::optional_set_schema::<SymbolSection>")]
    pub exclude: BTreeSet<SymbolSection>,
    /// Selects a commit, release, or served tree. Omitted reads the current tree or the package
    /// version pinned by the workspace, when one is pinned. A moved tree revision is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    /// The 1-based declaration page.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Declarations per page, at most 10,000.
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

/// The effective selection after applying the request's exclusions.
pub type SymbolSections = BTreeSet<SymbolSection>;

impl SymbolsParams {
    /// Applies the default sections, additions, and exclusions.
    #[must_use]
    pub fn selection(&self) -> SymbolSections {
        [SymbolSection::Documentation, SymbolSection::Source]
            .into_iter()
            .chain(self.include.iter().copied())
            .filter(|section| !self.exclude.contains(section))
            .collect()
    }

    /// Selects the existing exact-symbol read of `fqdn` that supplies the base facts.
    #[must_use]
    pub fn exact(
        &self,
        fqdn: &SymbolAddress,
        sections: &SymbolSections,
    ) -> symbol_read::ExactSymbolParams {
        symbol_read::ExactSymbolParams {
            context: self.context.clone(),
            fqdn: fqdn.clone(),
            registry: self.registry.map(Registry::from),
            include: SymbolInclude {
                documentation: sections.contains(&SymbolSection::Documentation),
                history: sections.contains(&SymbolSection::History),
            },
            revision: self.revision.clone(),
            page: self.page,
            max_results: self.max_results,
        }
    }
}

/// Most edges a declaration lists in one direction.
pub const CONTRIBUTION_EDGES_SHOWN_MAX: u64 = 5;

/// One returned declaration with its selected exact source and its edges.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolContribution {
    /// The declaration location and its associations to symbol facts.
    #[serde(flatten)]
    pub binding: symbol_read::SymbolContribution,
    /// Exact bytes of the declaration when selected and available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceExcerpt>,
    /// The known edges of the declaration, `in` before `out`; a direction without edges is
    /// omitted. Outgoing edges occur in this declaration. Incoming edges name the symbol, not
    /// one declaration, so each declaration lists the same ones. The `edges` tool lists every
    /// edge.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 2))]
    pub edges: Vec<ContributionEdges>,
}

/// The edges of a declaration in one direction: the first ones and the total.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContributionEdges {
    /// Whether the edges arrive at (`in`) or leave (`out`) the symbol.
    pub direction: TraversalDirection,
    /// The number of known edges in this direction.
    #[schemars(range(min = 1_u64))]
    pub total: u64,
    /// The number of edges listed, at most 5.
    #[schemars(range(min = 1_u64, max = CONTRIBUTION_EDGES_SHOWN_MAX))]
    pub shown: u64,
    /// The listed edges, in deterministic order.
    #[schemars(length(min = 1, max = CONTRIBUTION_EDGES_SHOWN_MAX))]
    pub edges: Vec<ContributionEdge>,
}

impl ContributionEdges {
    fn is_valid(&self) -> bool {
        u64::try_from(self.edges.len()).is_ok_and(|listed| listed == self.shown)
            && self.shown > 0
            && self.shown <= self.total.min(CONTRIBUTION_EDGES_SHOWN_MAX)
            && self.edges.iter().all(ContributionEdge::is_valid)
    }
}

/// One listed edge: its kind and the symbol at the other end, with where that symbol is
/// declared.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContributionEdge {
    /// The edge kind from its provider.
    pub kind: ExactKind,
    /// The symbol FQDN at the other end of the edge.
    pub fqdn: SymbolAddress,
    /// Repository-relative path of the other symbol's declaration. At most one of `path` and
    /// `unit` is present; neither when the declaration is not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<ProjectPath>,
    /// Released source unit of the other symbol's declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<SourceAddress>,
    /// One-based line where the other symbol's declaration begins, beside its `path` or `unit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64))]
    pub line: Option<u64>,
}

impl ContributionEdge {
    fn is_valid(&self) -> bool {
        self.kind.is_valid()
            && !(self.path.is_some() && self.unit.is_some())
            && (self.path.is_some() || self.unit.is_some()) == self.line.is_some()
            && self.line.is_none_or(|line| line > 0)
    }
}

impl SymbolContribution {
    fn is_valid_for(&self, symbol: &Symbol) -> bool {
        self.binding.is_valid_for(symbol)
            && self.edges.iter().all(ContributionEdges::is_valid)
            && match self.edges.as_slice() {
                [] | [_] => true,
                [first, second] => {
                    first.direction == TraversalDirection::In
                        && second.direction == TraversalDirection::Out
                }
                _ => false,
            }
            && self.source.as_ref().is_none_or(|source| {
                source.span.range == self.binding.range
                    && u64::try_from(source.text.len()).is_ok_and(|bytes| {
                        self.binding.range.end - self.binding.range.start == bytes
                    })
                    && match (&self.binding.path, &self.binding.unit) {
                        (Some(path), None) => {
                            source.span.unit.local_path() == Some(path.0.as_str())
                        }
                        (None, Some(unit)) => &source.span.unit == unit,
                        _ => false,
                    }
            })
    }
}

/// The exact symbol and its selected sections, even when it has no declarations.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FoundSymbol {
    /// The established logical symbol, including its canonical identity.
    pub symbol: Box<Symbol>,
    /// The revision this answer read.
    pub revision: Revision,
    /// Declaration bindings with their selected source, in deterministic order.
    #[schemars(length(max = PAGE_LIMIT_MAX))]
    pub declarations: Vec<SymbolContribution>,
    /// The requested page and complete declaration count.
    pub pagination: Pagination,
    /// The selected commit or release timeline, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<SymbolHistory>,
    /// The selected documentation that refers to the exact symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<DocumentationContext>,
    /// Read conditions sent to the server log.
    #[serde(skip)]
    pub warnings: Vec<ReadWarning>,
}

/// The requested symbol FQDN and the closest known candidates after a definite miss.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct MissingSymbol {
    /// The symbol FQDN absent at the selected revision.
    pub fqdn: SymbolAddress,
    /// The missing symbol message.
    pub message: String,
    /// Closest known symbols in ranked order.
    #[schemars(length(max = 3))]
    pub alternatives: Vec<SymbolAlternative>,
}

impl MissingSymbol {
    /// Rebuilds the displayed message after qualifying a symbol FQDN.
    pub fn refresh_message(&mut self) {
        self.message = missing_message(&self.fqdn);
    }
}

fn missing_message(fqdn: &SymbolAddress) -> String {
    format!("Symbol {} not found.", fqdn.as_str())
}

/// One entry per requested symbol FQDN, in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [
    {"symbols": [{"fqdn": "rift://symbol/rust/app/parser#parse", "reason": "no_results_found"}]}
]))]
pub struct SymbolsResult {
    /// The answer for each requested symbol FQDN, in request order.
    #[schemars(length(min = 1, max = symbol_read::SYMBOL_FQDNS_MAX))]
    pub symbols: Vec<SymbolResult>,
}

impl SymbolsResult {
    /// Checks that a backend answered each requested address, in request order.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &SymbolsParams) -> bool {
        if request.context.validate().is_err() {
            return false;
        }
        let explicit = request.registry.map(Registry::from);
        let context_registry = request.context.registry();
        if explicit
            .as_ref()
            .is_some_and(|registry| context_registry.as_ref() != Some(registry))
        {
            return false;
        }
        let registry = explicit.or(context_registry);
        self.symbols.len() == request.fqdn.as_slice().len()
            && self
                .symbols
                .iter()
                .zip(&request.fqdn)
                .all(|(answer, fqdn)| {
                    answer.is_valid_for_selection(
                        fqdn,
                        registry.as_ref(),
                        Some(&request.context.address_namespace()),
                    )
                })
    }
}

/// An exact symbol, a definite miss, or a typed cause of unavailability.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(untagged, deny_unknown_fields)]
#[schemars(transform = crate::schema::require_result_object)]
#[schemars(extend("examples" = [
    {"fqdn": "rift://symbol/rust/app/parser#parse", "reason": "no_results_found"}
]))]
pub enum SymbolResult {
    /// The exact identity was established.
    Found(Box<FoundSymbol>),
    /// The exact selection could not establish presence or absence.
    Unavailable {
        /// The requested canonical identity.
        fqdn: SymbolAddress,
        /// The selected revision, when established.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<Revision>,
        /// The cause of unavailability.
        reason: SymbolUnavailableReason,
        /// Read conditions sent to the server log.
        #[serde(skip)]
        warnings: Vec<ReadWarning>,
    },
    /// The selected revision proved the identity absent.
    Missing {
        /// The missing symbol and its closest known matches.
        symbol_not_found: MissingSymbol,
        /// The revision searched for the symbol.
        revision: Revision,
        /// The origin searched for this package symbol.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<crate::identity::ReleaseOrigin>,
        /// Read conditions sent to the server log.
        #[serde(skip)]
        warnings: Vec<ReadWarning>,
    },
}

impl SymbolResult {
    /// Revision selected by this answer, when established.
    #[must_use]
    pub fn revision(&self) -> Option<&Revision> {
        match self {
            Self::Found(found) => Some(&found.revision),
            Self::Missing { revision, .. } => Some(revision),
            Self::Unavailable { revision, .. } => revision.as_ref(),
        }
    }

    /// Adapts the base exact-symbol facts to the public MCP representation.
    #[must_use]
    pub fn from_exact(result: symbol_read::ExactSymbolResult, sections: &SymbolSections) -> Self {
        match result {
            symbol_read::ExactSymbolResult::Found {
                mut symbol,
                revision,
                mut declarations,
                pagination,
                history,
                documentation,
                warnings,
            } => {
                if !sections.contains(&SymbolSection::Documentation) {
                    symbol.documentation.clear();
                    for declaration in &mut declarations {
                        declaration.documentation_indices.clear();
                    }
                }
                Self::Found(Box::new(FoundSymbol {
                    symbol,
                    revision,
                    declarations: declarations
                        .into_iter()
                        .map(|binding| SymbolContribution {
                            binding,
                            source: None,
                            edges: Vec::new(),
                        })
                        .collect(),
                    pagination,
                    history: history.filter(|_| sections.contains(&SymbolSection::History)),
                    documentation: documentation
                        .filter(|_| sections.contains(&SymbolSection::Documentation)),
                    warnings,
                }))
            }
            symbol_read::ExactSymbolResult::Missing {
                symbol_not_found,
                revision,
                origin,
                warnings,
            } => Self::Missing {
                symbol_not_found: MissingSymbol {
                    message: missing_message(&symbol_not_found.fqdn),
                    fqdn: symbol_not_found.fqdn,
                    alternatives: symbol_not_found.alternatives,
                },
                revision,
                origin,
                warnings,
            },
            symbol_read::ExactSymbolResult::Unavailable {
                fqdn,
                revision,
                reason,
                warnings,
            } => Self::Unavailable {
                fqdn,
                revision,
                reason,
                warnings,
            },
        }
    }

    /// Checks the identity, revision, and projected declarations of a backend answer.
    #[must_use]
    pub fn is_valid_for(&self, requested: &SymbolAddress) -> bool {
        self.is_valid_for_selection(
            requested,
            None,
            self.revision().and_then(Revision::owner).as_ref(),
        )
    }

    /// Checks a backend answer against its requested address and defining registry.
    #[must_use]
    pub fn is_valid_for_selection(
        &self,
        requested: &SymbolAddress,
        registry: Option<&Registry>,
        context: Option<&crate::identity::SymbolAddressNamespace>,
    ) -> bool {
        let package = context.is_some_and(crate::identity::SymbolNamespace::is_package);
        if registry.is_some() && !package {
            return false;
        }
        match self {
            Self::Found(found) => {
                found.symbol.fqdn.as_ref() == Some(requested)
                    && requested.language() == found.symbol.language
                    && context.is_none_or(|context| found.revision.answers_for(context))
                    && registry
                        .is_none_or(|registry| found.symbol.registry.as_ref() == Some(registry))
                    && found.history.as_ref().is_none_or(|history| {
                        history.is_valid_for(requested)
                            && context.is_none_or(|owner| history.is_valid_in(requested, owner))
                    })
                    && u64::try_from(found.declarations.len())
                        .is_ok_and(|length| length <= PAGE_LIMIT_MAX)
                    && found
                        .declarations
                        .iter()
                        .all(|declaration| declaration.is_valid_for(&found.symbol))
            }
            Self::Unavailable { fqdn, revision, .. } => {
                fqdn == requested
                    && revision.as_ref().is_none_or(|revision| {
                        context.is_none_or(|context| revision.answers_for(context))
                    })
            }
            Self::Missing {
                symbol_not_found,
                revision,
                origin,
                ..
            } => {
                crate::identity::ReleaseOrigin::valid_selection(package, origin.as_ref(), registry)
                    && symbol_not_found.fqdn == *requested
                    && symbol_not_found.message == missing_message(requested)
                    && context.is_none_or(|context| revision.answers_for(context))
                    && symbol_not_found.alternatives.len() <= 3
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "rift://symbol/rust/app/parser#parse";
    const REVISION: &str = "rift://revision/tree/4e1b6c1ab5d6ddbd.1764460800000123";

    #[test]
    fn section_sets_apply_defaults_then_exclusions() {
        let defaults: SymbolsParams = serde_json::from_value(json!({"fqdn":ID})).expect("defaults");
        assert_eq!(
            defaults.selection(),
            SymbolSections::from([SymbolSection::Documentation, SymbolSection::Source])
        );
        let scoped: SymbolsParams = serde_json::from_value(json!({
            "fqdn": ID, "include": ["source", "history"], "exclude": ["source", "history"]
        }))
        .expect("typed sets");
        assert_eq!(
            scoped.selection(),
            SymbolSections::from([SymbolSection::Documentation])
        );
        let schema = serde_json::to_value(schemars::schema_for!(SymbolsParams)).expect("schema");
        let validator = jsonschema::validator_for(&schema).expect("validator");
        for rejected in [
            json!({"fqdn":ID, "include":{"history":true}}),
            json!({"fqdn":ID, "include":["history","history"]}),
            json!({"fqdn":ID, "exclude":["other"]}),
            json!({"fqdn":ID, "exclude":["source","source"]}),
            json!({"fqdn":ID, "include":["edges"]}),
        ] {
            assert!(!validator.is_valid(&rejected), "{rejected}");
            assert!(serde_json::from_value::<SymbolsParams>(rejected).is_err());
        }
    }

    #[test]
    fn exact_results_report_definite_misses_with_candidates()
    -> Result<(), Box<dyn std::error::Error>> {
        let schema = serde_json::to_value(schemars::schema_for!(SymbolResult))?;
        let validator = jsonschema::validator_for(&schema)?;
        let requested = SymbolAddress::parse(ID)?;
        for value in [
            json!({"symbol_not_found":{"fqdn":ID, "message":format!("Symbol {ID} not found."), "alternatives":[]}, "revision":REVISION}),
            json!({"fqdn": ID, "reason":"index_preparing"}),
            json!({
                "symbol":{"fqdn":ID,"language":"rust","name":"parse","kind":"function"},
                "revision":REVISION, "declarations":[],
                "pagination":{"page":1,"pages":0,"max_results":10,"total":0}
            }),
        ] {
            assert!(validator.is_valid(&value), "{value}");
            let answer: SymbolResult = serde_json::from_value(value.clone())?;
            assert!(answer.is_valid_for(&requested), "{answer:?}");
            assert_eq!(
                matches!(&answer, SymbolResult::Missing { .. }),
                value.get("symbol_not_found").is_some()
            );
            assert_eq!(serde_json::to_value(answer)?, value);
        }
        for invalid in [json!({}), json!({"outcome":"missing"}), json!({"fqdn":ID})] {
            assert!(!validator.is_valid(&invalid), "{invalid}");
            assert!(serde_json::from_value::<SymbolResult>(invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn contribution_edges_round_trip_with_direction_totals_and_locations()
    -> Result<(), Box<dyn std::error::Error>> {
        const MAIN: &str = "rift://symbol/rust/app#main";
        const NEXT: &str = "rift://symbol/rust/app/lexer#next";
        let contribution = |edges: serde_json::Value| {
            json!({
                "symbol":{"fqdn":ID,"language":"rust","name":"parse","kind":"function"},
                "revision":REVISION,
                "declarations":[{
                    "origin": {"location": "project", "source_kind": "authored"},
                    "path": "src/parser.rs", "range": {"start": 0, "end": 12}, "line": 1,
                    "signature_indices": [], "type_indices": [], "documentation_indices": [],
                    "edges": edges
                }],
                "pagination":{"page":1,"pages":1,"max_results":10,"total":1}
            })
        };
        let edge_in = json!({"direction": "in", "total": 7, "shown": 1, "edges": [
            {"kind": "calls", "fqdn": MAIN, "path": "src/main.rs", "line": 18}
        ]});
        let edge_out = json!({"direction": "out", "total": 1, "shown": 1, "edges": [
            {"kind": "calls", "fqdn": NEXT}
        ]});
        let schema = serde_json::to_value(schemars::schema_for!(SymbolResult))?;
        let validator = jsonschema::validator_for(&schema)?;
        let requested = SymbolAddress::parse(ID)?;
        let value = contribution(json!([edge_in, edge_out]));
        assert!(validator.is_valid(&value), "{value}");
        let answer: SymbolResult = serde_json::from_value(value.clone())?;
        assert!(answer.is_valid_for(&requested), "{answer:?}");
        let SymbolResult::Found(found) = &answer else {
            return Err("a found answer".into());
        };
        let [in_edges, out_edges] = found.declarations[0].edges.as_slice() else {
            return Err("two directions".into());
        };
        assert_eq!(
            (in_edges.direction, in_edges.total, in_edges.shown),
            (TraversalDirection::In, 7, 1)
        );
        assert_eq!(in_edges.edges[0].line, Some(18));
        assert_eq!(out_edges.edges[0].path, None);
        assert_eq!(serde_json::to_value(&answer)?, value);

        let six = (0..6)
            .map(|index| json!({"kind": "calls", "fqdn": format!("{MAIN}{index}")}))
            .collect::<Vec<_>>();
        for (refused, by_schema) in [
            (json!([edge_out, edge_in]), false),
            (json!([edge_in, edge_in]), false),
            (
                json!([{"direction": "in", "total": 1, "shown": 2, "edges": [
                    {"kind": "calls", "fqdn": MAIN}, {"kind": "calls", "fqdn": NEXT}
                ]}]),
                false,
            ),
            (
                json!([{"direction": "in", "total": 2, "shown": 1, "edges": [
                    {"kind": "calls", "fqdn": MAIN}, {"kind": "calls", "fqdn": NEXT}
                ]}]),
                false,
            ),
            (
                json!([{"direction": "in", "total": 9, "shown": 6, "edges": six}]),
                true,
            ),
            (
                json!([{"direction": "in", "total": 1, "shown": 1, "edges": [
                    {"kind": "calls", "fqdn": MAIN, "path": "src/main.rs"}
                ]}]),
                false,
            ),
            (
                json!([{"direction": "in", "total": 0, "shown": 0, "edges": []}]),
                true,
            ),
        ] {
            let value = contribution(refused);
            if by_schema {
                assert!(!validator.is_valid(&value), "{value}");
            }
            let answer: SymbolResult = serde_json::from_value(value.clone())?;
            assert!(!answer.is_valid_for(&requested), "{value}");
        }
        Ok(())
    }

    #[test]
    fn exact_answers_match_the_requested_defining_registry()
    -> Result<(), Box<dyn std::error::Error>> {
        const PACKAGE_ID: &str = "rift://symbol/typescript/@scope/parser#parse";
        let request: SymbolsParams = serde_json::from_value(
            json!({"fqdn": PACKAGE_ID, "registry": "npmjs.org", "context": {"kind":"package","manager":"npm","registry":"npmjs.org","name":"@scope/parser"}}),
        )?;
        let [fqdn] = request.fqdn.as_slice() else {
            return Err("one requested fqdn".into());
        };
        let exact = request.exact(fqdn, &request.selection());
        assert_eq!(exact.registry, request.registry.map(Registry::from));
        for (registry, answers) in [("npmjs.org", true), ("registry.example", false)] {
            let answer: symbol_read::ExactSymbolResult = serde_json::from_value(json!({
                "outcome": "missing",
                "symbol_not_found": {"fqdn": PACKAGE_ID, "alternatives": []},
                "revision": "rift://revision/npm/@scope/parser@1.2.3",
                "origin": {"kind":"registry","endpoint":registry}
            }))?;
            assert_eq!(answer.is_valid_for_request(&exact), answers);
            let answer = SymbolsResult {
                symbols: vec![SymbolResult::from_exact(answer, &request.selection())],
            };
            assert_eq!(answer.is_valid_for_request(&request), answers);
        }
        Ok(())
    }

    #[test]
    fn one_id_and_a_one_element_list_are_the_same_request() -> Result<(), Box<dyn std::error::Error>>
    {
        const OTHER: &str = "rift://symbol/rust/app/parser#Parser";
        let one: SymbolsParams = serde_json::from_value(json!({"fqdn": ID}))?;
        let listed: SymbolsParams = serde_json::from_value(json!({"fqdn": [ID]}))?;
        assert_eq!(one, listed);
        assert_eq!(
            serde_json::to_value(&listed)?,
            json!({"fqdn": ID, "context": {"kind":"local"}, "page": 1, "max_results": 10})
        );
        let many: SymbolsParams = serde_json::from_value(json!({"fqdn": [OTHER, ID]}))?;
        assert_eq!(
            many.fqdn.as_slice(),
            [SymbolAddress::parse(OTHER)?, SymbolAddress::parse(ID)?]
        );
        let schema = serde_json::to_value(schemars::schema_for!(SymbolsParams))?;
        let validator = jsonschema::validator_for(&schema)?;
        for accepted in [
            json!({"fqdn": ID}),
            json!({"fqdn": [ID]}),
            json!({"fqdn": [OTHER, ID]}),
        ] {
            assert!(validator.is_valid(&accepted), "{accepted}");
        }
        let too_many = (0..=symbol_read::SYMBOL_FQDNS_MAX)
            .map(|index| format!("rift://symbol/rust/app/parser#f{index}"))
            .collect::<Vec<_>>();
        for refused in [
            json!({"id": ID}),
            json!({"fqdn": ID, "id": ID}),
            json!({"fqdn": []}),
            json!({"fqdn": [ID, ID]}),
            json!({"fqdn": too_many}),
        ] {
            assert!(!validator.is_valid(&refused), "{refused}");
            assert!(serde_json::from_value::<SymbolsParams>(refused).is_err());
        }
        Ok(())
    }
}
