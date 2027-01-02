//! The `symbols` tool answer: each symbol with its sources.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::identity::{SourceAddress, SourceTarget, SymbolAddress};
use crate::read::ExactKind;
use crate::symbol_read::{
    SYMBOL_CLOSEST_MAX, SymbolCandidatesParams, SymbolCandidatesResult, SymbolLibrary,
    UnreadablePlace,
};

use super::{SymbolCandidateReads, SymbolInclude, SymbolsParams};

/// Each requested symbol with its sources, in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("examples" = [
    {"symbols":[{"symbol":"rift://symbol/typescript/app/parser#parse","name":"parse","sources":[{"source":"rift://source?namespace=local&path=parser.ts#0-24","path":"parser.ts","line":1,"kind":"function","visibility":"export","preview":"export function parse() {}","lines":1}],"page":1,"pages":1}]},
    {"symbols":[{"symbol":"rift://symbol/typescript/app/parser#absent","sources":[],"closest":["rift://symbol/typescript/app/parser#parse"]}]},
]))]
pub struct SymbolsResult {
    /// What the answer read, as its context line names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<crate::context::AnswerContext>,
    /// One entry for each requested address.
    #[schemars(length(min = 1, max = crate::symbol_read::SYMBOL_FQDNS_MAX))]
    pub symbols: Vec<SymbolEntry>,
    /// Files that kept changing and languages served as text only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<crate::read::ReadWarning>,
}

/// One requested symbol and the page of its sources.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolEntry {
    /// The requested address.
    pub symbol: SymbolAddress,
    /// The declared name. Absent when no source declares the symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The sources on this page.
    pub sources: Vec<SymbolSourceEntry>,
    /// The project uses this symbol, but Rift cannot read its declaration. Ask `edges`
    /// for the uses in the project.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undeclared: bool,
    /// The package or standard library the address belongs to, when Rift cannot read its
    /// declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<SymbolLibrary>,
    /// What keeps Rift from checking whether the symbol exists: the file or folder the address
    /// points into, when Rift has no permission to open it, or the `Cargo.toml` with a syntax
    /// error that can hide the name of its crate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unreadable: Option<UnreadablePlace>,
    /// The served symbols closest to an address that does not exist, nearest first.
    /// Present only for such an address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = SYMBOL_CLOSEST_MAX))]
    pub closest: Option<Vec<SymbolAddress>>,
    /// The page of sources. Starts at 1. Absent when the symbol has no source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64))]
    pub page: Option<u64>,
    /// The number of pages of sources. Absent when the symbol has no source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pages: Option<u64>,
}

/// One source of a symbol: where it is written, and the parts `include` asks for.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolSourceEntry {
    /// The source address. Pass it to `sources` to read the code, or to `symbols` and
    /// `edges` as `source` to select this source alone.
    pub source: SourceAddress,
    /// The file path. Absent for a source without a file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The line where the source begins. Absent when its bytes are not served.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64))]
    pub line: Option<u64>,
    /// The kind of declaration, in the language's own terms, such as `function`.
    pub kind: ExactKind,
    /// How widely the declaration is visible, in the language's own terms, such as `pub`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    /// The dialect of the source when it is not the base language, such as `tsx`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect: Option<String>,
    /// The doc comment, with `include` documentation. Absent when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<String>,
    /// The nearest edges in each direction and their totals, with `include` edges. Absent when
    /// Rift holds no edges for the source, as for a language it makes none for, or when the
    /// global index did not give those of a standard library source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edges: Option<SourceEdges>,
    /// The first lines of the code, with `include` preview.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    /// The number of lines of the code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u64>,
}

/// The nearest edges of one source in each direction.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceEdges {
    /// Edges that reach this source. Without `out`, only the uses in the project.
    #[serde(rename = "in")]
    pub incoming: EdgeGroup,
    /// Edges that leave this source. Absent when the global index did not give the edges of a
    /// standard library source; a total of 0 says that there are none.
    #[serde(rename = "out", default, skip_serializing_if = "Option::is_none")]
    pub outgoing: Option<EdgeGroup>,
}

/// The first edges of one direction and their total. `edges` pages through all of them and adds
/// those of a configured language server.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeGroup {
    /// The number of edges in this direction.
    pub total: u64,
    /// The first edges, at most 5.
    pub items: Vec<SourceEdge>,
}

/// One edge: its kind, the symbol at its other end, and where that symbol is.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceEdge {
    /// The kind of relation, such as `calls` or `has_type`.
    pub kind: String,
    /// The symbol at the other end.
    pub symbol: SymbolAddress,
    /// The file of the other symbol. Absent for a package without indexed source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// The line of the other symbol. Absent with `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1_u64))]
    pub line: Option<u64>,
    /// The package or runtime release that holds the other symbol, such as
    /// `stdlib/rust@1.98.1`. Absent for a symbol of the project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 4096))]
    pub release: Option<String>,
}

impl SymbolsResult {
    /// Presents the candidate reads of `params`: every source of every candidate under its
    /// symbol, with the parts `params` includes.
    #[must_use]
    pub fn present(reads: SymbolCandidateReads, params: &SymbolsParams) -> Self {
        let SymbolCandidateReads {
            context,
            symbols,
            warnings,
            ..
        } = reads;
        Self {
            context,
            symbols: symbols
                .into_iter()
                .map(|read| SymbolEntry::present(read, params))
                .collect(),
            warnings,
        }
    }

    /// Whether the answer names the requested addresses in request order.
    #[must_use]
    pub fn is_valid_for_request(&self, params: &SymbolsParams) -> bool {
        self.symbols.len() == params.symbol.as_slice().len()
            && self
                .symbols
                .iter()
                .zip(&params.symbol)
                .all(|(entry, symbol)| {
                    &entry.symbol == symbol
                        && entry.is_valid()
                        && entry.sources.iter().all(|source| {
                            params.source.as_ref().is_none_or(|selected| {
                                SymbolCandidatesParams::accepts_selected_source(
                                    selected,
                                    &source.source,
                                )
                            })
                        })
                })
    }
}

impl SymbolEntry {
    fn present(read: SymbolCandidatesResult, params: &SymbolsParams) -> Self {
        let SymbolCandidatesResult {
            fqdn,
            candidates,
            pagination,
            undeclared,
            library,
            unreadable,
            closest,
        } = read;
        let missing = pagination.total == 0;
        let name = candidates
            .first()
            .map(|candidate| candidate.symbol.name.clone());
        let sources = candidates
            .into_iter()
            .flat_map(|candidate| {
                let kind = candidate.symbol.kind;
                candidate
                    .sources
                    .into_iter()
                    .map(move |source| SymbolSourceEntry::present(source, kind.clone(), params))
            })
            .collect();
        Self {
            symbol: fqdn,
            name,
            sources,
            undeclared,
            closest: (missing && !undeclared && library.is_none() && unreadable.is_none())
                .then_some(closest),
            library,
            unreadable,
            page: (!missing).then_some(pagination.page),
            pages: (!missing).then_some(pagination.pages),
        }
    }

    fn is_valid(&self) -> bool {
        let missing = self.page.is_none();
        self.page.is_some() == self.pages.is_some()
            && (!missing || self.sources.is_empty())
            && (!self.undeclared || (missing && self.closest.is_none()))
            && (self.unreadable.is_none() || (missing && self.library.is_none()))
            && (self.closest.is_none()
                || (missing && self.library.is_none() && self.unreadable.is_none()))
            && self
                .closest
                .as_ref()
                .is_none_or(|closest| closest.len() <= SYMBOL_CLOSEST_MAX)
    }
}

impl SymbolSourceEntry {
    fn present(
        source: crate::symbol_read::SymbolSource,
        kind: ExactKind,
        params: &SymbolsParams,
    ) -> Self {
        let path = match source.uri.target() {
            SourceTarget::Path(path) => Some(path.clone()),
            _ => None,
        };
        let documentation = (params.includes(SymbolInclude::Documentation)
            && !source.documentation.is_empty())
        .then(|| {
            source
                .documentation
                .iter()
                .map(|block| block.text.as_str())
                .collect::<Vec<_>>()
                .join("\n\n")
        });
        Self {
            path,
            line: source.line,
            kind,
            visibility: source.visibility,
            dialect: source.language.dialect,
            documentation,
            edges: None,
            preview: params
                .includes(SymbolInclude::Preview)
                .then_some(source.preview)
                .flatten(),
            lines: source.lines,
            source: source.uri,
        }
    }
}
