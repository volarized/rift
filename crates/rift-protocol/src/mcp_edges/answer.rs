//! The `edges` tool answer: each symbol with its edges, paged in each direction on its own.

use std::collections::BTreeSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::{SourceAddress, SymbolAddress};
use crate::read::{EdgeDerivation, EdgeProvider};

use super::EdgesParams;

/// Each requested symbol with the page of its edges, in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [
    {"symbols":[{"symbol":"rift://symbol/typescript/app/parser#parse","edges":{"out":{"total":1,"items":[{"kind":"calls","symbol":"rift://symbol/typescript/app/lexer#next","path":"lexer.ts","line":1,"at":[{"source":"rift://source?namespace=local&path=parser.ts#0-48","line":3,"derivation":"resolution"}]}]}},"page":1,"pages":1}]},
]))]
pub struct EdgesToolResult {
    /// What the answer read, as its context line names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<crate::context::AnswerContext>,
    /// One entry for each requested address.
    #[schemars(length(min = 1, max = crate::symbol_read::SYMBOL_FQDNS_MAX))]
    pub symbols: Vec<SymbolEdges>,
    /// Unavailable capabilities and library sources. Absent when nothing did.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<EdgeWarning>,
    /// Read conditions recorded in the server log.
    #[serde(skip)]
    pub logged: Vec<crate::read::ReadWarning>,
}

/// Why an answer lacks a capability or a library source. The rows stay as they are.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "code", deny_unknown_fields, rename_all = "snake_case")]
pub enum EdgeWarning {
    /// A language or engine request could not provide edges.
    CapabilityUnavailable {
        /// The language and the reason its answer is missing.
        detail: String,
    },
    /// `[global] enabled = false`, so no source of the standard library is read.
    GlobalAccessDisabled {
        /// The number of standard library targets without a source.
        targets: u64,
    },
    /// The global index had not answered when the edges were read. The same request sent again
    /// after the answer names the sources.
    GlobalAnswerPending {
        /// The number of library targets without a source.
        targets: u64,
    },
    /// The global index did not answer.
    GlobalApiUnavailable {
        /// The number of standard library targets without a source.
        targets: u64,
        /// Bounded class of the failure.
        failure_class: crate::read::GlobalFailureClass,
    },
    /// The global index advertised a publication this version cannot read.
    GlobalPublicationIncompatible {
        /// The number of standard library targets without a source.
        targets: u64,
        /// Bounded class of the failure.
        failure_class: crate::read::GlobalFailureClass,
    },
    /// The global index returned an invalid or truncated response.
    GlobalResponseInvalid {
        /// The number of standard library targets without a source.
        targets: u64,
        /// Bounded class of the failure.
        failure_class: crate::read::GlobalFailureClass,
    },
}

impl EdgeWarning {
    /// The wire code of this warning.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::CapabilityUnavailable { .. } => "capability_unavailable",
            Self::GlobalAccessDisabled { .. } => "global_access_disabled",
            Self::GlobalAnswerPending { .. } => "global_answer_pending",
            Self::GlobalApiUnavailable { .. } => "global_api_unavailable",
            Self::GlobalPublicationIncompatible { .. } => "global_publication_incompatible",
            Self::GlobalResponseInvalid { .. } => "global_response_invalid",
        }
    }

    /// The number of library targets without a source.
    #[must_use]
    pub const fn targets(&self) -> u64 {
        match self {
            Self::CapabilityUnavailable { .. } => 0,
            Self::GlobalAccessDisabled { targets }
            | Self::GlobalAnswerPending { targets }
            | Self::GlobalApiUnavailable { targets, .. }
            | Self::GlobalPublicationIncompatible { targets, .. }
            | Self::GlobalResponseInvalid { targets, .. } => *targets,
        }
    }

    /// The class of the failure, for a warning that names one.
    #[must_use]
    pub const fn failure_class(&self) -> Option<crate::read::GlobalFailureClass> {
        match self {
            Self::CapabilityUnavailable { .. }
            | Self::GlobalAccessDisabled { .. }
            | Self::GlobalAnswerPending { .. } => None,
            Self::GlobalApiUnavailable { failure_class, .. }
            | Self::GlobalPublicationIncompatible { failure_class, .. }
            | Self::GlobalResponseInvalid { failure_class, .. } => Some(*failure_class),
        }
    }

    /// This warning with the larger of the target counts of `self` and `other` when both name
    /// the same condition; `other` is dropped otherwise.
    pub fn merge(&mut self, other: &Self) -> bool {
        if self.code() != other.code() || self.failure_class() != other.failure_class() {
            return false;
        }
        let targets = self.targets().max(other.targets());
        match self {
            Self::CapabilityUnavailable { .. } => return self == other,
            Self::GlobalAccessDisabled { targets: held }
            | Self::GlobalAnswerPending { targets: held }
            | Self::GlobalApiUnavailable { targets: held, .. }
            | Self::GlobalPublicationIncompatible { targets: held, .. }
            | Self::GlobalResponseInvalid { targets: held, .. } => *held = targets,
        }
        true
    }
}

/// One requested symbol and the page of its edges.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolEdges {
    /// The requested address.
    pub symbol: SymbolAddress,
    /// The edges on this page, in the directions the request names.
    pub edges: EdgeDirections,
    /// The served symbols closest to an address that does not exist, nearest first.
    /// Present only for such an address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = crate::symbol_read::SYMBOL_CLOSEST_MAX))]
    pub closest: Option<Vec<SymbolAddress>>,
    /// The standard library the address belongs to, when Rift does not read that library and
    /// the project does not use the symbol. Whether the symbol exists is then not known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<crate::symbol_read::SymbolLibrary>,
    /// What keeps Rift from checking whether the symbol exists: the file or folder the address
    /// points into, when Rift has no permission to open it, or the `Cargo.toml` with a syntax
    /// error that can hide the name of its crate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable: Option<crate::symbol_read::UnreadablePlace>,
    /// The project uses the symbol, and Rift finds no declaration of it there, as for a symbol
    /// of a library. `in` lists the uses that Rift's own analysis finds, and those a language
    /// engine found for an earlier question. The edges that leave the symbol are not listed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undeclared: bool,
    /// The page. Starts at 1.
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// The number of pages: the most any direction needs, at least 1.
    #[schemars(range(min = 1_u64))]
    pub pages: u64,
}

/// The edges of one symbol, one group for each direction the request names.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeDirections {
    /// Edges that reach the symbol.
    #[serde(default, rename = "in", skip_serializing_if = "Option::is_none")]
    pub incoming: Option<EdgePage>,
    /// Edges that leave the symbol.
    #[serde(default, rename = "out", skip_serializing_if = "Option::is_none")]
    pub outgoing: Option<EdgePage>,
}

/// One page of the edges of one direction, and the total of that direction.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgePage {
    /// The number of edges in this direction.
    pub total: u64,
    /// The position of the first item of this page among all edges of the direction.
    /// Absent on the first page and on a page without edges.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 2_u64))]
    pub first: Option<u64>,
    /// The edges of this page.
    pub items: Vec<EdgeItem>,
}

/// One edge: its kind, the symbol at its other end, and each line where it is written.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeItem {
    /// The kind of relation, such as `calls` or `has_type`.
    pub kind: String,
    /// The symbol at the other end.
    pub symbol: SymbolAddress,
    /// The file of the other symbol, or of the source of it that this edge reaches.
    /// Absent for a package without indexed source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The line of the other symbol, or of the source of it that this edge reaches.
    /// Absent with `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64))]
    pub line: Option<u64>,
    /// The package or runtime release that holds the other symbol, such as `stdlib/rust@1.98.1`.
    /// Absent for a symbol of the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub release: Option<String>,
    /// The source of the other symbol that this edge reaches. Present only when the other
    /// symbol has several sources, such as the overloads of a Java method.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<SourceAddress>,
    /// Where the relation is written.
    #[schemars(length(min = 1))]
    pub at: Vec<EdgeAt>,
    /// The tools that found the edge, with `include` providers.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub providers: BTreeSet<EdgeProvider>,
}

/// One place where an edge is written.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeAt {
    /// The source that holds the line. Pass it to `sources` to read the code.
    pub source: SourceAddress,
    /// The line where the relation is written. Absent when the bytes are not served.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64))]
    pub line: Option<u64>,
    /// How the tool established the relation.
    pub derivation: EdgeDerivation,
}

impl EdgesToolResult {
    /// Whether the answer names the requested addresses in request order. A symbol with fewer
    /// pages than the request asks for answers empty lists.
    #[must_use]
    pub fn is_valid_for_request(&self, params: &EdgesParams) -> bool {
        self.symbols.len() == params.symbol.as_slice().len()
            && self
                .symbols
                .iter()
                .zip(&params.symbol)
                .all(|(entry, symbol)| &entry.symbol == symbol)
    }
}
