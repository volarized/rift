//! The facets MCP response with edges tied to actual declaration locations.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::facets_read::FacetDeclaration;
use crate::mcp_edges::SymbolEdge;
use crate::read::{Pagination, ReadWarning, SymbolId};
use crate::revision::Revision;
use crate::symbol_read::SymbolUnavailableReason;

/// A declaration with its source, syntax, and observed edges.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Facet {
    /// The declaration's location, source, and syntax.
    #[serde(flatten)]
    pub facet: FacetDeclaration,
    /// Edges with a physical occurrence in this declaration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edges: Vec<SymbolEdge>,
}

/// The declarations of one symbol at a selected revision.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = facet_examples)]
pub struct SymbolFacets {
    /// The symbol ID whose declarations were read.
    pub symbol: SymbolId,
    /// Declarations in symbol order.
    pub declarations: Vec<Facet>,
    /// The requested page and complete declaration count.
    pub pagination: Pagination,
    /// The revision read.
    pub revision: Revision,
    /// Read conditions recorded in the server log.
    #[serde(skip)]
    pub warnings: Vec<ReadWarning>,
}

/// A symbol whose declarations could not be read; the other entries of the answer stand.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UnavailableFacets {
    /// The requested symbol ID.
    pub symbol: SymbolId,
    /// The cause of unavailability.
    pub reason: SymbolUnavailableReason,
}

/// The declarations of one requested symbol, or a typed cause of unavailability.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(untagged)]
pub enum FacetsEntry {
    /// The declarations were read.
    Read(SymbolFacets),
    /// The read of this symbol failed.
    Unavailable(UnavailableFacets),
}

impl FacetsEntry {
    /// The answer for `symbol` when its read failed with `reason`.
    #[must_use]
    pub const fn unavailable(symbol: SymbolId, reason: SymbolUnavailableReason) -> Self {
        Self::Unavailable(UnavailableFacets { symbol, reason })
    }

    /// The requested symbol ID.
    #[must_use]
    pub const fn symbol(&self) -> &SymbolId {
        match self {
            Self::Read(facets) => &facets.symbol,
            Self::Unavailable(unavailable) => &unavailable.symbol,
        }
    }
}

/// The declarations of each requested symbol, one entry per symbol in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = crate::schema::wrap_symbol_facets_examples)]
pub struct FacetsResult {
    /// The declarations of each requested symbol, in request order.
    #[schemars(length(min = 1, max = crate::symbol_read::SYMBOL_IDS_MAX))]
    pub symbols: Vec<FacetsEntry>,
}

impl From<crate::read::FacetsResult> for FacetsResult {
    fn from(result: crate::read::FacetsResult) -> Self {
        Self {
            symbols: result
                .symbols
                .into_iter()
                .map(|symbol| FacetsEntry::Read(SymbolFacets::from(symbol)))
                .collect(),
        }
    }
}

impl From<crate::read::SymbolFacets> for SymbolFacets {
    fn from(result: crate::read::SymbolFacets) -> Self {
        Self {
            symbol: result.symbol,
            declarations: result
                .declarations
                .into_iter()
                .map(|facet| Facet {
                    facet,
                    edges: Vec::new(),
                })
                .collect(),
            pagination: result.pagination,
            revision: result.revision,
            warnings: result.warnings,
        }
    }
}

// The shared facet example remains valid when no captured edge is present.
fn facet_examples(schema: &mut schemars::Schema) {
    let shared = schemars::schema_for!(crate::read::SymbolFacets);
    if let Some(examples) = shared.get("examples") {
        schema.insert("examples".to_owned(), examples.clone());
    }
}
