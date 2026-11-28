//! The facets MCP response with edges tied to actual declaration locations.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::facets_read::FacetDeclaration;
use crate::mcp_symbol::SymbolEdge;
use crate::read::{Pagination, ReadWarning, SymbolId};
use crate::revision::Revision;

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
pub struct FacetsResult {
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

impl From<crate::read::FacetsResult> for FacetsResult {
    fn from(result: crate::read::FacetsResult) -> Self {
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
    let shared = schemars::schema_for!(crate::read::FacetsResult);
    if let Some(examples) = shared.get("examples") {
        schema.insert("examples".to_owned(), examples.clone());
    }
}
