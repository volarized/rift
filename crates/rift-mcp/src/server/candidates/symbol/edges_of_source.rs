//! The nearest edges of each source an answer of `symbols` shows.

use std::collections::{BTreeMap, BTreeSet};

use futures_util::future::BoxFuture;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress};
use rift_protocol::mcp_edges::{CandidateEdge, EdgesRequest, EdgesResult};
use rift_protocol::mcp_symbol::{
    EdgeGroup, SourceEdge, SourceEdges, SymbolInclude, SymbolSourceEntry, SymbolsParams,
    SymbolsRequest, SymbolsResult,
};
use rift_protocol::symbol_read::{SYMBOL_FQDNS_MAX, SYMBOL_MAX_RESULTS, SymbolCandidatesParams};

use super::super::{RiftMcp, ToolFailure};
use super::edge_answer::PlacedFirst;
use crate::blocking::completing_answer;
use crate::output::Json;
use crate::server::RequestDeadline;

/// The edges one direction shows; `edges` reads the rest.
const EDGES_PER_DIRECTION: usize = 5;

/// The most sources whose edges one answer reads at a time. Each read holds the edges of its
/// source.
const SOURCES_AT_A_TIME_MAX: usize = 3;

/// The most edges of one direction placed by a lookup; the rest stay listed without a place.
pub(super) const EDGES_EXAMINED_MAX: usize = 2 * SYMBOL_FQDNS_MAX;

#[cfg(test)]
tokio::task_local! {
    /// Counts the addresses whose closest symbols the lookups of places read.
    pub(super) static CLOSEST_READS: std::sync::Arc<std::sync::atomic::AtomicUsize>;
}

impl RiftMcp {
    /// Replaces the edges of each source of the project in `result` with those the publication
    /// of the answer knows without a language engine, and logs why. The text, and the edges of
    /// library sources, hold nothing an engine said and stay.
    ///
    /// # Errors
    ///
    /// Returns the failure of [`Self::attach_source_edges`].
    pub(in crate::server) async fn leave_engines_out(
        &self,
        result: &mut SymbolsResult,
        params: &SymbolsParams,
        request: &SymbolsRequest,
        moved: crate::server::MovedTree,
    ) -> Result<(), ToolFailure> {
        rift_tracing::warn!(
            component = "mcp",
            operation = "symbols",
            error = %moved.failure,
            "the edges of the sources leave the language engines out"
        );
        let reads = crate::server::AnswerReads::without_engines(moved.publication);
        let edges = Box::pin(self.attach_source_edges(result, params, request));
        crate::server::LIST_DEADLINE
            .scope(
                moved.deadline,
                crate::server::ANSWER_READS.scope(reads, edges),
            )
            .await
    }

    /// Adds the nearest edges to each local source of `result`, when `params` includes them;
    /// an answer that leaves the language engines out reads the sources of the project alone.
    /// A local source in a language for which no edges are made keeps none: nothing is read for
    /// it, and one line of the log names these languages. The reads wait for their workers as
    /// [`completing_answer`] says.
    ///
    /// # Errors
    ///
    /// Returns the first failure of a read in the project: an answer without these edges would
    /// read as one of symbols that have none.
    pub(in crate::server) async fn attach_source_edges(
        &self,
        result: &mut SymbolsResult,
        params: &SymbolsParams,
        request: &SymbolsRequest,
    ) -> Result<(), ToolFailure> {
        if !params.includes(SymbolInclude::Edges) || !request.context.is_local() {
            return Ok(());
        }
        let edges = self.under_one_deadline(Box::pin(async {
            let deadline = self.request_deadline().await;
            let mut first = None::<BoxFuture<'_, Result<(), ToolFailure>>>;
            let mut others = Vec::<BoxFuture<'_, Result<(), ToolFailure>>>::new();
            let mut without_edges = BTreeSet::new();
            for entry in &mut result.symbols {
                for source in &mut entry.sources {
                    let local = match source.source.namespace() {
                        SourceNamespace::Local => true,
                        SourceNamespace::Stdlib if !crate::server::engines_left_out() => false,
                        _ => continue,
                    };
                    let language = entry.symbol.language();
                    if local && !rift_index::produces_calls(&language) {
                        without_edges.insert(language.identity_segment());
                        continue;
                    }
                    let read = self.attach_edges(request, &entry.symbol, source, deadline);
                    if local && first.is_none() {
                        first = Some(Box::pin(read));
                    } else {
                        others.push(Box::pin(read));
                    }
                }
            }
            if !without_edges.is_empty() {
                rift_tracing::debug!(
                    component = "mcp",
                    operation = "symbols",
                    languages = ?without_edges,
                    "no edges are made for this language"
                );
            }
            // The first read of a local source can build what the others share, while they would
            // only hold workers and wait for it.
            if let Some(first) = first {
                first.await?;
            }
            // One worker of the lane stays free for the reads of other answers.
            let workers = self.lanes.read.rayon_pool.current_num_threads();
            let at_a_time = workers.saturating_sub(1).clamp(1, SOURCES_AT_A_TIME_MAX);
            stream::iter(others)
                .buffer_unordered(at_a_time)
                .try_collect::<()>()
                .await
        }));
        completing_answer(edges).await
    }

    /// Reads the edges of `source`, a source of `symbol`, into it. A source for which analysis
    /// published no edges keeps none. The server log names each source whose read failed.
    ///
    /// # Errors
    ///
    /// Returns the failure of a read in the project.
    async fn attach_edges(
        &self,
        request: &SymbolsRequest,
        symbol: &SymbolAddress,
        source: &mut SymbolSourceEntry,
        deadline: RequestDeadline,
    ) -> Result<(), ToolFailure> {
        let read = self.edges_of_source(request, symbol, &source.source, deadline);
        source.edges = match read.await {
            Ok(edges) => edges,
            Err(error) => {
                rift_tracing::warn!(
                    component = "mcp",
                    operation = "symbols",
                    symbol = %symbol,
                    source = %source.source,
                    %error,
                    "the edges of a source could not be read"
                );
                if !is_collection_gap(&error) {
                    return Err(error);
                }
                None
            }
        };
        Ok(())
    }

    /// Every edge of `source`, counted, with the nearest ones of each direction. A standard
    /// library source whose edges the global index did not give keeps the uses of the project
    /// alone, has no outgoing direction, and the server log says why. A local source whose
    /// language engine failed or passed `deadline` keeps the edges the publication knows
    /// without it, and the server log says why. `None` for a library source of which the global
    /// index gave no edges and which the project does not use.
    ///
    /// # Errors
    ///
    /// Returns the failure of a read in the project.
    async fn edges_of_source(
        &self,
        request: &SymbolsRequest,
        symbol: &SymbolAddress,
        source: &SourceAddress,
        deadline: RequestDeadline,
    ) -> Result<Option<SourceEdges>, ToolFailure> {
        let mut incoming = BTreeMap::new();
        let mut outgoing = BTreeMap::new();
        let mut cursor: Option<String> = None;
        let library = source.namespace() == SourceNamespace::Stdlib;
        let mut index_failure = None;
        loop {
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
            let read = self.edges_page(edges, source, deadline).await;
            let Json(EdgesResult { symbols, .. }) = match read {
                Ok(read) => read,
                // The edges of the pages before the failure are no count of all edges.
                Err(error) if library => {
                    incoming.clear();
                    outgoing.clear();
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
        if library {
            for used in self.project_uses(symbol, source).await? {
                incoming
                    .entry((used.kind.as_ref().to_owned(), used.from))
                    .or_insert(None);
            }
        }
        let answered = index_failure.is_none();
        if let Some(error) = index_failure {
            rift_tracing::warn!(
                component = "mcp",
                operation = "symbols",
                symbol = %symbol,
                source = %source,
                uses = incoming.len(),
                %error,
                "the global index gave no edges of a library source; the uses of the project stay"
            );
            if incoming.is_empty() {
                return Ok(None);
            }
        }
        let incoming = self
            .edge_group(request, source, incoming, library, deadline)
            .await?
            .0;
        let outgoing = if answered {
            let (group, _) = self
                .edge_group(request, source, outgoing, library, deadline)
                .await?;
            Some(group)
        } else {
            None
        };
        Ok(Some(SourceEdges { incoming, outgoing }))
    }

    /// Reads the edges of `source`: all at once for a source of the project, else the page
    /// `edges` names. When the language engine of a source of the current tree fails or
    /// `deadline` ended, the read gives what the publication knows without engines. The files
    /// of a commit and the staged ones are in the snapshot of the answer, so their read does not
    /// end with `deadline`; one that asks the global index does.
    ///
    /// # Errors
    ///
    /// Returns the failure of the read without engines, or of the global index.
    async fn edges_page(
        &self,
        edges: EdgesRequest,
        source: &SourceAddress,
        deadline: RequestDeadline,
    ) -> Result<Json<EdgesResult>, ToolFailure> {
        let current = super::reads_current_tree(edges.revision.as_ref(), source);
        let asks_engines = current && !crate::server::engines_left_out();
        let at_hand = super::reads_project_files(edges.revision.as_ref(), source);
        let read = if (asks_engines || !at_hand) && deadline.is_spent() {
            Err(crate::server::deadline_failure("symbols"))
        } else {
            Box::pin(self.read_edges_cut(edges.clone(), &mut None, super::EdgeCut::Every)).await
        };
        match read {
            Err(error) if asks_engines => {
                rift_tracing::warn!(
                    component = "mcp",
                    operation = "symbols",
                    source = %source,
                    %error,
                    "the edges of a source leave the language engines out"
                );
                let mut held = None;
                let read = self.read_edges_cut(edges, &mut held, super::EdgeCut::Every);
                crate::server::without_engines(Box::pin(read)).await
            }
            read => read,
        }
    }

    /// The first edges of one direction in the order of `edges`: by kind, then edges whose
    /// symbol has a file before those without, then address.
    ///
    /// The lookups are bounded, not only the output: at most [`EDGES_EXAMINED_MAX`] edges are
    /// placed by a lookup, in batches of one list each. In the files of the project the edges
    /// still to show are looked up before the rest of the first list, because most have a
    /// file. A lookup there reads the publication or the snapshot of the answer and is always
    /// made; one for a library ends with `deadline`.
    /// The edges past that stay listed without a place. Also gives how many edges were
    /// looked up.
    ///
    /// # Errors
    ///
    /// Returns the failure of a lookup in the files of the project.
    pub(super) async fn edge_group(
        &self,
        request: &SymbolsRequest,
        near: &SourceAddress,
        edges: BTreeMap<(String, SymbolAddress), Option<SourceAddress>>,
        library: bool,
        deadline: RequestDeadline,
    ) -> Result<(EdgeGroup, usize), ToolFailure> {
        let total = u64::try_from(edges.len()).unwrap_or(u64::MAX);
        let edges: Vec<_> = edges.into_iter().collect();
        let mut items = Vec::new();
        let mut examined = 0_usize;
        let at_hand = !library && super::reads_project_files(request.revision.as_ref(), near);
        for kind in edges.chunk_by(|left, right| left.0.0 == right.0.0) {
            let wanted = EDGES_PER_DIRECTION.saturating_sub(items.len());
            if wanted == 0 {
                break;
            }
            let mut ordered = PlacedFirst::default();
            // One symbol can fail the lookup of its whole list, so only the first list splits.
            let (list, later) = kind.split_at(kind.len().min(SYMBOL_FQDNS_MAX));
            let (first, rest) = list.split_at(if at_hand { wanted.min(list.len()) } else { 0 });
            let batches = first
                .chunks(SYMBOL_FQDNS_MAX)
                .chain(rest.chunks(SYMBOL_FQDNS_MAX))
                .chain(later.chunks(SYMBOL_FQDNS_MAX));
            for batch in batches {
                // The cap decides before any lookup. The publication holds the places in the
                // current tree, and the snapshot those at a Git revision; a library waits for
                // the global index.
                let room = EDGES_EXAMINED_MAX.saturating_sub(examined);
                let allowed = if !at_hand && deadline.is_spent() {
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
                    let state = (request.revision.as_ref(), Some(near));
                    self.local_sources_of(state, &asked).await?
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
        Ok((EdgeGroup { total, items }, examined))
    }

    /// The local sources of each of `symbols` (at most [`rift_protocol::symbol_read::SYMBOL_FQDNS_MAX`] distinct ones)
    /// with their files and lines, read in one request; a symbol that has none maps to none.
    /// They are those of the state of the files that a read of `source` at `revision` answers
    /// from: a commit or the staged files that the address of `source` names itself count as
    /// well. The files of a submodule are not looked up, and the server log says so. The read
    /// waits for its workers as [`completing_answer`] says. No symbol has a place when analysis
    /// published no usable declarations of them, and the server log says so.
    ///
    /// # Errors
    ///
    /// Returns any other failure of the read: a symbol without a place reads as one that has no
    /// file.
    pub(in crate::server) async fn local_sources_of(
        &self,
        (revision, source): (
            Option<&rift_protocol::revision::Revision>,
            Option<&SourceAddress>,
        ),
        symbols: &[SymbolAddress],
    ) -> Result<BTreeMap<SymbolAddress, Vec<PlacedSource>>, ToolFailure> {
        let named = super::git_state(source, None);
        if named
            .as_ref()
            .is_some_and(|state| state.submodule.is_some())
        {
            rift_tracing::warn!(
                component = "mcp",
                operation = "read.edges",
                symbols = symbols.len(),
                "the places of the symbols that edges in a submodule reach are left out"
            );
            return Ok(BTreeMap::new());
        }
        let revision = if named.is_some() {
            Some(rift_protocol::revision::Revision::staged())
        } else if let Some(revision) = revision {
            Some(revision.clone())
        } else {
            super::source_revision(source).map_err(super::super::read_failure)?
        };
        let lookup = serde_json::from_value::<SymbolsRequest>(serde_json::json!({
            "fqdn": symbols,
            "revision": revision,
            "max_results": SYMBOL_MAX_RESULTS,
        }))
        .map_err(|error| {
            super::super::read_failure(
                rift_error::errors::server::read_invalid()
                    .field("symbol")
                    .violation(error.to_string())
                    .error(),
            )
        })?;
        let read = completing_answer(Box::pin(self.read_held_symbols(lookup))).await;
        let Json(reads) = match read {
            Ok(reads) => reads,
            Err(error) => {
                rift_tracing::warn!(
                    component = "mcp",
                    operation = "read.edges",
                    symbols = symbols.len(),
                    %error,
                    "the places of the symbols that edges reach could not be read"
                );
                return if is_collection_gap(&error) {
                    Ok(BTreeMap::new())
                } else {
                    Err(error)
                };
            }
        };
        #[cfg(test)]
        let _ = CLOSEST_READS.try_with(|read| {
            let missing = reads.symbols.iter().filter(|read| !read.closest.is_empty());
            read.fetch_add(missing.count(), std::sync::atomic::Ordering::Relaxed)
        });
        Ok(reads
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
            .collect())
    }
}

/// Whether `failure` says that analysis published nothing usable for the read. That is a gap in
/// what Rift collected, not a read that failed.
fn is_collection_gap(failure: &ToolFailure) -> bool {
    let ToolFailure::Registered(refused, _) = failure else {
        return false;
    };
    refused.registered().slug() == rift_error::errors::server::read_no_results::SLUG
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

#[cfg(test)]
mod tests {
    use rift_error::errors::server;

    use super::super::super::read_failure;
    use super::is_collection_gap;

    /// Only an analysis without usable results is a gap. A read that failed, or whose selection
    /// does not match, stays an error.
    #[test]
    fn only_a_read_without_results_is_a_collection_gap() {
        let nothing = server::read_no_results().operation("symbols").detail("a");
        assert!(is_collection_gap(&read_failure(nothing.error())));
        let selection = server::read_selection().operation("symbols").detail("a");
        assert!(!is_collection_gap(&read_failure(selection.error())));
        let task = server::read_task().operation("symbols").detail("a");
        assert!(!is_collection_gap(&read_failure(task.error())));
    }
}
