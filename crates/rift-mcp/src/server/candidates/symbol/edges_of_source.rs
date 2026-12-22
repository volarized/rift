//! The nearest edges of each source an answer of `symbols` shows.

use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress};
use rift_protocol::mcp_edges::{EdgesRequest, EdgesResult};
use rift_protocol::mcp_symbol::{
    EdgeGroup, SourceEdge, SourceEdges, SymbolInclude, SymbolsParams, SymbolsRequest, SymbolsResult,
};
use rift_protocol::symbol_read::SYMBOL_MAX_RESULTS;

use super::super::RiftMcp;
use super::edge_answer::PlacedFirst;
use crate::output::Json;

/// The edges one direction shows; `edges` reads the rest.
const EDGES_PER_DIRECTION: usize = 5;

/// The most pages of edge entries read to count the edges of one source.
const EDGE_PAGES_MAX: usize = 64;

impl RiftMcp {
    /// Adds the nearest edges to each local source of `result`, when `params` includes them.
    /// A source whose edges cannot be read keeps none, and the server log names it.
    pub(in crate::server) async fn attach_source_edges(
        &self,
        result: &mut SymbolsResult,
        params: &SymbolsParams,
        request: &SymbolsRequest,
    ) {
        if !params.includes(SymbolInclude::Edges) || !request.context.is_local() {
            return;
        }
        for entry in &mut result.symbols {
            for source in &mut entry.sources {
                if !matches!(
                    source.source.namespace(),
                    SourceNamespace::Local | SourceNamespace::Stdlib
                ) {
                    continue;
                }
                if let Ok(edges) = self
                    .edges_of_source(request, &entry.symbol, &source.source)
                    .await
                {
                    source.edges = Some(edges);
                } else {
                    rift_tracing::warn!(
                        component = "mcp",
                        operation = "symbols",
                        symbol = %entry.symbol,
                        source = %source.source,
                        "the edges of a source could not be read"
                    );
                }
            }
        }
    }

    async fn edges_of_source(
        &self,
        request: &SymbolsRequest,
        symbol: &SymbolAddress,
        source: &SourceAddress,
    ) -> Result<SourceEdges, super::super::ToolFailure> {
        let mut incoming = BTreeMap::new();
        let mut outgoing = BTreeMap::new();
        let mut cursor: Option<String> = None;
        let library = source.namespace() == SourceNamespace::Stdlib;
        for _ in 0..EDGE_PAGES_MAX {
            let edges: EdgesRequest = serde_json::from_value(serde_json::json!({
                "fqdn": symbol,
                "source": source,
                "revision": request.revision,
                "max_results": SYMBOL_MAX_RESULTS,
                "edge_cursor": cursor,
            }))
            .map_err(|error| {
                super::super::read_failure(
                    rift_error::errors::server::read_invalid()
                        .field("source")
                        .violation(error.to_string())
                        .error(),
                )
            })?;
            let read = Box::pin(self.read_edges(edges)).await;
            let Json(EdgesResult { symbols, .. }) = match read {
                Ok(read) => read,
                // The uses of the project stay when the global index gives no edges.
                Err(_) if library => break,
                Err(error) => return Err(error),
            };
            for read in symbols {
                for candidate in read.candidates {
                    for edge in candidate.edges {
                        if let Some(from) = edge.from_symbol {
                            incoming.entry((edge.kind.0, from)).or_insert(None);
                        } else {
                            let reached = edge
                                .entries
                                .iter()
                                .filter_map(|entry| entry.target_source.clone())
                                .find(|target| target.namespace() != SourceNamespace::Local);
                            let held = outgoing.entry((edge.kind.0, edge.to)).or_insert(None);
                            if held.is_none() {
                                *held = reached;
                            }
                        }
                    }
                }
                cursor = read.next_cursor;
            }
            if cursor.is_none() {
                break;
            }
        }
        if library {
            for used in self.project_uses(symbol, source).await? {
                incoming
                    .entry((used.kind.as_ref().to_owned(), used.from))
                    .or_insert(None);
            }
        }
        Ok(SourceEdges {
            incoming: self.edge_group(request, source, incoming, library).await,
            outgoing: self.edge_group(request, source, outgoing, library).await,
        })
    }

    /// The first edges of one direction in the order of `edges`: by kind, then edges whose
    /// symbol has a file before those without, then address.
    async fn edge_group(
        &self,
        request: &SymbolsRequest,
        near: &SourceAddress,
        edges: BTreeMap<(String, SymbolAddress), Option<SourceAddress>>,
        library: bool,
    ) -> EdgeGroup {
        let total = u64::try_from(edges.len()).unwrap_or(u64::MAX);
        let edges: Vec<_> = edges.into_iter().collect();
        let mut items = Vec::new();
        for kind in edges.chunk_by(|left, right| left.0.0 == right.0.0) {
            let wanted = EDGES_PER_DIRECTION.saturating_sub(items.len());
            if wanted == 0 {
                break;
            }
            let mut ordered = PlacedFirst::default();
            for ((kind, symbol), reached) in kind {
                let item = self
                    .source_edge(request, near, kind, symbol, reached.as_ref(), library)
                    .await;
                let placed = item.path.is_some();
                ordered.push(item, placed);
                if ordered.placed_len() >= wanted {
                    break;
                }
            }
            items.extend(ordered.into_ordered().take(wanted));
        }
        EdgeGroup { total, items }
    }

    async fn source_edge(
        &self,
        request: &SymbolsRequest,
        near: &SourceAddress,
        kind: &str,
        symbol: &SymbolAddress,
        reached: Option<&SourceAddress>,
        library: bool,
    ) -> SourceEdge {
        let held = reached.and_then(|target| {
            self.release_places(&BTreeSet::from([target.clone()]))
                .remove(target)
        });
        let (path, line, release) = if let Some(held) = held.filter(|_| !library) {
            (Some(held.path), held.line, Some(held.release))
        } else {
            let (mut path, mut line) = self.place_symbol(request, near, symbol).await;
            if library && path.is_none() {
                // A neighbor of a library source is placed in the release of that source.
                (path, line) = self
                    .library_place(near, symbol)
                    .await
                    .map_or((None, None), |(path, line)| (Some(path), line));
            }
            (path, line, None)
        };
        SourceEdge {
            kind: kind.to_owned(),
            symbol: symbol.clone(),
            path,
            line,
            release,
        }
    }

    /// The file and line of the local source of `symbol` in the file of `near`, else its first
    /// local source; none when it has no file. A module spelled in two dialects is placed in
    /// the dialect of the source whose edges are shown.
    async fn place_symbol(
        &self,
        request: &SymbolsRequest,
        near: &SourceAddress,
        symbol: &SymbolAddress,
    ) -> (Option<String>, Option<u64>) {
        let sources = self.local_sources(request.revision.as_ref(), symbol).await;
        let nearest = match near.target() {
            SourceTarget::Path(path) => sources.iter().find(|source| &source.path == path),
            _ => None,
        };
        nearest
            .or_else(|| sources.first())
            .map_or((None, None), |source| {
                (Some(source.path.clone()), source.line)
            })
    }

    /// The local sources of `symbol` with their files and lines, in answer order; empty when
    /// the symbol has none or cannot be read.
    pub(in crate::server) async fn local_sources(
        &self,
        revision: Option<&rift_protocol::revision::Revision>,
        symbol: &SymbolAddress,
    ) -> Vec<PlacedSource> {
        self.local_sources_of(revision, std::slice::from_ref(symbol))
            .await
            .remove(symbol)
            .unwrap_or_default()
    }

    /// The local sources of each of `symbols` (at most [`rift_protocol::symbol_read::SYMBOL_FQDNS_MAX`] distinct ones)
    /// with their files and lines, read in one request; a symbol that has none or cannot be
    /// read maps to none.
    pub(in crate::server) async fn local_sources_of(
        &self,
        revision: Option<&rift_protocol::revision::Revision>,
        symbols: &[SymbolAddress],
    ) -> BTreeMap<SymbolAddress, Vec<PlacedSource>> {
        let Ok(lookup) = serde_json::from_value::<SymbolsRequest>(serde_json::json!({
            "fqdn": symbols,
            "revision": revision,
            "max_results": SYMBOL_MAX_RESULTS,
        })) else {
            return BTreeMap::new();
        };
        let Ok(Json(reads)) = Box::pin(self.read_symbols(lookup)).await else {
            return BTreeMap::new();
        };
        reads
            .symbols
            .into_iter()
            .map(|read| {
                let sources = read
                    .candidates
                    .into_iter()
                    .flat_map(|candidate| candidate.sources)
                    .filter_map(
                        |source| match (source.uri.namespace(), source.uri.target()) {
                            (SourceNamespace::Local, SourceTarget::Path(path)) => {
                                Some(PlacedSource {
                                    path: path.clone(),
                                    line: source.line,
                                    source: source.uri,
                                })
                            }
                            _ => None,
                        },
                    )
                    .collect();
                (read.fqdn, sources)
            })
            .collect()
    }
}

/// One local source of a symbol with its file and line.
#[derive(Clone, Debug)]
pub(in crate::server) struct PlacedSource {
    pub(in crate::server) source: SourceAddress,
    pub(in crate::server) path: String,
    pub(in crate::server) line: Option<u64>,
}
