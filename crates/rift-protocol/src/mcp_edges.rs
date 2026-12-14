//! The MCP request and result of an edge read: the known edges of one symbol or a list.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::{KnownRegistry, Registry, ReleaseOrigin, SymbolAddress};
use crate::read::{ExactKind, ReadWarning, TraversalDirection};
use crate::revision::Revision;
use crate::symbol_read::{SYMBOL_FQDNS_MAX, SymbolFqdns, SymbolUnavailableReason};

/// Most edges one symbol's entry lists.
pub const SYMBOL_EDGES_MAX: u64 = 10_000;

/// Reads the known edges of one symbol, or of each symbol of a list, at a selected revision.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.109"))]
#[schemars(extend("examples" = [
    {"fqdn": "rift://symbol/rust/app/parser#parse"},
    {"fqdn": ["rift://symbol/rust/app/parser#parse", "rift://symbol/rust/app/parser#Parser"]}
]))]
pub struct EdgesParams {
    /// Source owner selected for this read. Omitted selects the served project.
    #[serde(default, deserialize_with = "crate::identity::deserialize_mcp_context")]
    #[schemars(with = "crate::identity::SymbolNamespace<crate::identity::KnownRegistry>")]
    pub context: crate::identity::SymbolNamespace,

    /// Canonical symbol address, or a list of distinct addresses. The answer holds one
    /// entry per address, in request order.
    pub fqdn: SymbolFqdns,
    /// Selects the defining registry of a package symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<KnownRegistry>,
    /// Selects a commit, release, or served tree. Omitted reads the current tree or the package
    /// version pinned by the workspace, when one is pinned. A moved tree revision is refused.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
}

/// One known edge of a symbol.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolEdge {
    /// Whether the edge arrives at (`in`) or leaves (`out`) the selected symbol.
    pub direction: TraversalDirection,
    /// The edge kind from its provider.
    pub kind: ExactKind,
    /// The symbol FQDN at the other end of the edge.
    pub symbol: SymbolAddress,
}

/// The known edges of one requested symbol, its definite absence, or a typed cause of
/// unavailability.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum SymbolEdges {
    /// The symbol was established at the selected revision; its known edges follow.
    Found {
        /// The requested symbol FQDN.
        fqdn: SymbolAddress,
        /// The revision the edges were read at.
        revision: Revision,
        /// The origin selected for a package release.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<ReleaseOrigin>,
        /// Known edges, `in` before `out`, each once, in deterministic order.
        #[schemars(length(max = SYMBOL_EDGES_MAX))]
        edges: Vec<SymbolEdge>,
        /// Read conditions sent to the server log.
        #[serde(skip)]
        warnings: Vec<ReadWarning>,
    },
    /// The selected revision proved the symbol absent.
    Missing {
        /// The requested symbol FQDN.
        fqdn: SymbolAddress,
        /// The revision searched for the symbol.
        revision: Revision,
        /// The origin searched for this package symbol.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<ReleaseOrigin>,
        /// Read conditions sent to the server log.
        #[serde(skip)]
        warnings: Vec<ReadWarning>,
    },
    /// The read could not establish the symbol or its edges.
    Unavailable {
        /// The requested symbol FQDN.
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
}

impl SymbolEdges {
    /// The answer for `fqdn` when its read failed with `reason`.
    #[must_use]
    pub const fn unavailable(fqdn: SymbolAddress, reason: SymbolUnavailableReason) -> Self {
        Self::Unavailable {
            fqdn,
            revision: None,
            reason,
            warnings: Vec::new(),
        }
    }

    /// The requested symbol FQDN.
    #[must_use]
    pub const fn fqdn(&self) -> &SymbolAddress {
        match self {
            Self::Found { fqdn, .. }
            | Self::Missing { fqdn, .. }
            | Self::Unavailable { fqdn, .. } => fqdn,
        }
    }

    /// The requested symbol FQDN, for a boundary that rewrites its owner.
    pub const fn fqdn_mut(&mut self) -> &mut SymbolAddress {
        match self {
            Self::Found { fqdn, .. }
            | Self::Missing { fqdn, .. }
            | Self::Unavailable { fqdn, .. } => fqdn,
        }
    }

    /// The revision this entry was read at, absent only from an unavailable read that
    /// established none.
    #[must_use]
    pub const fn revision(&self) -> Option<&Revision> {
        match self {
            Self::Found { revision, .. } | Self::Missing { revision, .. } => Some(revision),
            Self::Unavailable { revision, .. } => revision.as_ref(),
        }
    }

    /// The known edges: empty unless the symbol was found.
    #[must_use]
    pub fn edges(&self) -> &[SymbolEdge] {
        match self {
            Self::Found { edges, .. } => edges,
            Self::Missing { .. } | Self::Unavailable { .. } => &[],
        }
    }

    /// The read conditions sent to the server log.
    pub const fn warnings_mut(&mut self) -> &mut Vec<ReadWarning> {
        match self {
            Self::Found { warnings, .. }
            | Self::Missing { warnings, .. }
            | Self::Unavailable { warnings, .. } => warnings,
        }
    }
}

/// One entry per requested symbol FQDN, in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [
    {"symbols": [{
        "outcome": "found",
        "fqdn": "rift://symbol/rust/app/parser#parse",
        "revision": "rift://revision/tree/4e1b6c1ab5d6ddbd.1764460800000123",
        "edges": [
            {"direction": "in", "kind": "calls", "symbol": "rift://symbol/rust/app#main"},
            {"direction": "out", "kind": "calls", "symbol": "rift://symbol/rust/app/lexer#next"}
        ]
    }]}
]))]
pub struct EdgesResult {
    /// The edges of each requested symbol FQDN, in request order.
    #[schemars(length(min = 1, max = SYMBOL_FQDNS_MAX))]
    pub symbols: Vec<SymbolEdges>,
}

impl EdgesResult {
    /// Checks that a backend answered each requested address, in request order, with edges
    /// in deterministic order and each edge once.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &EdgesParams) -> bool {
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
            && self.symbols.iter().zip(&request.fqdn).all(|(entry, fqdn)| {
                let edges = entry.edges();
                let answered = entry
                    .revision()
                    .is_none_or(|revision| revision.answers_for(&request.context));
                let package = request.context.is_package();
                let selected = match entry {
                    SymbolEdges::Found { origin, .. } | SymbolEdges::Missing { origin, .. } => {
                        ReleaseOrigin::valid_selection(package, origin.as_ref(), registry.as_ref())
                    }
                    SymbolEdges::Unavailable { .. } => package || request.registry.is_none(),
                };
                entry.fqdn() == fqdn
                    && selected
                    && answered
                    && u64::try_from(edges.len()).is_ok_and(|count| count <= SYMBOL_EDGES_MAX)
                    && edges.iter().all(|edge| edge.kind.is_valid())
                    && edges.windows(2).all(|pair| pair[0] < pair[1])
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "rift://symbol/rust/app/parser#parse";

    #[test]
    fn edges_name_in_and_out_and_refuse_the_former_directions()
    -> Result<(), Box<dyn std::error::Error>> {
        let request: EdgesParams = serde_json::from_value(json!({"fqdn": [ID]}))?;
        let answer: EdgesResult = serde_json::from_value(json!({"symbols": [{
            "outcome": "found",
            "fqdn": ID,
            "revision": "rift://revision/tree/4e1b6c1ab5d6ddbd.1764460800000123",
            "edges": [
                {"direction": "in", "kind": "calls", "symbol": "rift://symbol/rust/app#main"},
                {"direction": "out", "kind": "calls", "symbol": "rift://symbol/rust/app/lexer#next"}
            ]
        }]}))?;
        assert!(answer.is_valid_for_request(&request));
        for former in ["incoming", "outgoing"] {
            assert!(
                serde_json::from_value::<SymbolEdge>(json!({
                    "direction": former, "kind": "calls", "symbol": ID
                }))
                .is_err()
            );
        }
        let schema = serde_json::to_value(schemars::schema_for!(EdgesParams))?;
        let validator = jsonschema::validator_for(&schema)?;
        assert!(validator.is_valid(&json!({"fqdn": ID})));
        assert!(!validator.is_valid(&json!({"fqdn": ID, "include": ["edges"]})));
        Ok(())
    }

    #[test]
    fn each_entry_names_its_outcome() -> Result<(), Box<dyn std::error::Error>> {
        const TREE: &str = "rift://revision/tree/4e1b6c1ab5d6ddbd.1764460800000123";
        let request: EdgesParams =
            serde_json::from_value(json!({"fqdn": [ID, "rift://symbol/rust/app#main"]}))?;
        let answer: EdgesResult = serde_json::from_value(json!({"symbols": [
            {"outcome": "missing", "fqdn": ID, "revision": TREE},
            {"outcome": "unavailable", "fqdn": "rift://symbol/rust/app#main", "reason": "read_failed"}
        ]}))?;
        assert!(answer.is_valid_for_request(&request));
        assert!(answer.symbols.iter().all(|entry| entry.edges().is_empty()));
        for refused in [
            json!({"outcome": "found", "fqdn": ID, "edges": []}),
            json!({"outcome": "missing", "fqdn": ID, "revision": TREE, "edges": []}),
            json!({"fqdn": ID, "revision": TREE, "edges": []}),
        ] {
            assert!(
                serde_json::from_value::<SymbolEdges>(refused.clone()).is_err(),
                "{refused}"
            );
        }
        Ok(())
    }
}
