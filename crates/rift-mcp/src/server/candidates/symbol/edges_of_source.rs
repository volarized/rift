//! The nearest edges of each source an answer of `symbols` shows.

use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress};
use rift_protocol::mcp_edges::{CandidateEdge, EdgesRequest, EdgesResult};
use rift_protocol::mcp_symbol::{
    EdgeGroup, SourceEdge, SourceEdges, SymbolInclude, SymbolsParams, SymbolsRequest, SymbolsResult,
};
use rift_protocol::symbol_read::{SYMBOL_FQDNS_MAX, SYMBOL_MAX_RESULTS, SymbolCandidatesParams};

use super::super::RiftMcp;
use super::edge_answer::PlacedFirst;
use crate::output::Json;

/// The edges one direction shows; `edges` reads the rest.
const EDGES_PER_DIRECTION: usize = 5;

/// The most edges of one direction placed by a lookup; the rest stay listed without a place.
pub(super) const EDGES_EXAMINED_MAX: usize = 2 * SYMBOL_FQDNS_MAX;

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
        self.under_one_deadline(Box::pin(async {
            let deadline = self.request_deadline().await;
            for entry in &mut result.symbols {
                for source in &mut entry.sources {
                    if !matches!(
                        source.source.namespace(),
                        SourceNamespace::Local | SourceNamespace::Stdlib
                    ) {
                        continue;
                    }
                    match self
                        .edges_of_source(request, &entry.symbol, &source.source, deadline)
                        .await
                    {
                        Ok(edges) => source.edges = Some(edges),
                        Err(error) => {
                            rift_tracing::warn!(
                                component = "mcp",
                                operation = "symbols",
                                symbol = %entry.symbol,
                                source = %source.source,
                                %error,
                                "the edges of a source could not be read"
                            );
                        }
                    }
                }
            }
        }))
        .await;
    }

    /// Every edge of `source`, counted, with the nearest ones of each direction. A standard
    /// library source whose edges the global index did not give keeps the uses of the project
    /// alone, has no outgoing direction, and the server log says why.
    ///
    /// # Errors
    ///
    /// Returns the failure of a page read, and `read_unavailable` when pages remain after
    /// `deadline` or [`EDGE_PAGES_MAX`]: a count of some pages is no count of the edges.
    /// Returns the failure of the global index for a library source the project does not use.
    #[expect(
        clippy::too_many_lines,
        reason = "one loop reads the pages of a source"
    )]
    async fn edges_of_source(
        &self,
        request: &SymbolsRequest,
        symbol: &SymbolAddress,
        source: &SourceAddress,
        deadline: crate::server::RequestDeadline,
    ) -> Result<SourceEdges, super::super::ToolFailure> {
        let mut incoming = BTreeMap::new();
        let mut outgoing = BTreeMap::new();
        let mut cursor: Option<String> = None;
        let mut held = None;
        let library = source.namespace() == SourceNamespace::Stdlib;
        let mut index_failure = None;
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
            let read = if deadline.is_spent() {
                Err(crate::server::deadline_failure("symbols"))
            } else {
                Box::pin(self.read_edges_held(edges, &mut held)).await
            };
            let Json(EdgesResult { symbols, .. }) = match read {
                Ok(read) => read,
                // The edges of the pages before the failure are no count of all edges.
                Err(error) if library => {
                    incoming.clear();
                    outgoing.clear();
                    cursor = None;
                    index_failure = Some(error);
                    break;
                }
                Err(error) => return Err(error),
            };
            for read in symbols {
                for candidate in read.candidates {
                    for edge in candidate.edges {
                        let leaves = leaves(&edge, symbol, &candidate.sources);
                        if let Some(from) = edge.from_symbol
                            && edge.to == *symbol
                        {
                            let key = (edge.kind.0.clone(), from);
                            incoming.entry(key).or_insert(None);
                        }
                        if leaves {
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
        if cursor.is_some() {
            return Err(super::super::read_failure(
                rift_error::errors::server::read_unavailable()
                    .operation("symbols")
                    .detail("the source has more edges than one read counts")
                    .error(),
            ));
        }
        if library {
            for used in self.project_uses(symbol, source).await? {
                incoming
                    .entry((used.kind.as_ref().to_owned(), used.from))
                    .or_insert(None);
            }
        }
        let answered = index_failure.is_none();
        if let Some(error) = index_failure {
            if incoming.is_empty() {
                return Err(error);
            }
            rift_tracing::warn!(
                component = "mcp",
                operation = "symbols",
                symbol = %symbol,
                source = %source,
                %error,
                "the global index gave no edges of a library source; the uses of the project stay"
            );
        }
        let incoming = self
            .edge_group(request, source, incoming, library, deadline)
            .await
            .0;
        let outgoing = if answered {
            let (group, _) = self
                .edge_group(request, source, outgoing, library, deadline)
                .await;
            Some(group)
        } else {
            None
        };
        Ok(SourceEdges { incoming, outgoing })
    }

    /// The first edges of one direction in the order of `edges`: by kind, then edges whose
    /// symbol has a file before those without, then address.
    ///
    /// The lookups are bounded, not only the output: at most [`EDGES_EXAMINED_MAX`] edges are
    /// placed by a lookup, in batches of one list each, and none once `deadline` is spent.
    /// The edges past that stay listed without a place. Also gives how many edges were
    /// looked up.
    pub(super) async fn edge_group(
        &self,
        request: &SymbolsRequest,
        near: &SourceAddress,
        edges: BTreeMap<(String, SymbolAddress), Option<SourceAddress>>,
        library: bool,
        deadline: crate::server::RequestDeadline,
    ) -> (EdgeGroup, usize) {
        let total = u64::try_from(edges.len()).unwrap_or(u64::MAX);
        let edges: Vec<_> = edges.into_iter().collect();
        let mut items = Vec::new();
        let mut examined = 0_usize;
        for kind in edges.chunk_by(|left, right| left.0.0 == right.0.0) {
            let wanted = EDGES_PER_DIRECTION.saturating_sub(items.len());
            if wanted == 0 {
                break;
            }
            let mut ordered = PlacedFirst::default();
            for batch in kind.chunks(SYMBOL_FQDNS_MAX) {
                // The cap and the deadline decide before any lookup, the place cache included.
                let room = EDGES_EXAMINED_MAX.saturating_sub(examined);
                let allowed = if deadline.is_spent() {
                    0
                } else {
                    room.min(batch.len())
                };
                let reached: BTreeSet<_> = batch[..allowed]
                    .iter()
                    .filter_map(|(_, target)| target.clone())
                    .filter(|_| !library)
                    .collect();
                let cached = self.release_places(&reached);
                let mut held = Vec::with_capacity(batch.len());
                let mut asked = Vec::<SymbolAddress>::new();
                for (index, ((_, symbol), target)) in batch.iter().enumerate() {
                    let may_look = index < allowed;
                    let place = target
                        .as_ref()
                        .filter(|_| may_look && !library)
                        .and_then(|target| cached.get(target).cloned());
                    if place.is_none() && may_look && !asked.contains(symbol) {
                        asked.push(symbol.clone());
                    }
                    held.push((place, may_look));
                }
                examined = examined.saturating_add(allowed);
                let located = if asked.is_empty() {
                    BTreeMap::new()
                } else {
                    self.local_sources_of(request.revision.as_ref(), &asked)
                        .await
                };
                for (((kind, symbol), _), (place, may_look)) in batch.iter().zip(held) {
                    let item = if let Some(place) = place {
                        SourceEdge {
                            kind: kind.clone(),
                            symbol: symbol.clone(),
                            path: Some(place.path),
                            line: place.line,
                            release: Some(place.release),
                        }
                    } else {
                        let (mut path, mut line) = located
                            .get(symbol)
                            .map_or((None, None), |sources| nearest_place(near, sources));
                        if library
                            && path.is_none()
                            && may_look
                            && examined < EDGES_EXAMINED_MAX
                            && !deadline.is_spent()
                        {
                            // A neighbor of a library source is placed in the release of that source.
                            examined += 1;
                            (path, line) = self
                                .library_place(near, symbol)
                                .await
                                .map_or((None, None), |(path, line)| (Some(path), line));
                        }
                        SourceEdge {
                            kind: kind.clone(),
                            symbol: symbol.clone(),
                            path,
                            line,
                            release: None,
                        }
                    };
                    let placed = item.path.is_some();
                    ordered.push(item, placed);
                }
                if ordered.placed_len() >= wanted {
                    break;
                }
            }
            items.extend(ordered.into_ordered().take(wanted));
        }
        (EdgeGroup { total, items }, examined)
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

/// Whether `edge` leaves `symbol` at one of `sources`.
///
/// A read of both directions names the owner of every edge it met on the way in. Such an edge
/// can also leave the symbol, as a recursive call does, and it can reach another symbol, as
/// `overrides` does beside `contains` at the name of a method.
fn leaves(edge: &CandidateEdge, symbol: &SymbolAddress, sources: &[SourceAddress]) -> bool {
    edge.from_symbol.as_ref().is_none_or(|from| {
        from == symbol
            && sources
                .iter()
                .any(|source| SymbolCandidatesParams::accepts_selected_source(source, &edge.from))
    })
}

/// The file and line of the source of a symbol in the file of `near`, else its first source;
/// none when it has none. A module spelled in two dialects is placed in the dialect of the
/// source whose edges are shown.
fn nearest_place(near: &SourceAddress, sources: &[PlacedSource]) -> (Option<String>, Option<u64>) {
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

/// One local source of a symbol with its file and line.
#[derive(Clone, Debug)]
pub(in crate::server) struct PlacedSource {
    pub(in crate::server) source: SourceAddress,
    pub(in crate::server) path: String,
    pub(in crate::server) line: Option<u64>,
}
