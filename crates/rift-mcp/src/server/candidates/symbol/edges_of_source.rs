//! The nearest edges of each source an answer of `symbols` shows.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use futures_util::future::BoxFuture;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use rift_protocol::identity::{SourceAddress, SourceNamespace, SourceTarget, SymbolAddress};
use rift_protocol::mcp_edges::{CandidateEdge, EdgeEntry, EdgesRequest, EdgesResult};
use rift_protocol::mcp_symbol::{
    EdgeGroup, SourceEdge, SourceEdges, SymbolInclude, SymbolSourceEntry, SymbolsParams,
    SymbolsRequest, SymbolsResult,
};
use rift_protocol::read::EdgeKind;
use rift_protocol::symbol_read::{SYMBOL_FQDNS_MAX, SYMBOL_MAX_RESULTS, SymbolCandidatesParams};

use super::super::{RiftMcp, ToolFailure};
use super::edge_answer::PlacedFirst;
use crate::global::unnamed::LibraryNames;
use crate::output::Json;
use crate::server::RequestDeadline;
use crate::server::candidates::graph_query::edges::targets::{
    ReleasePlace, StandardTargets, names_by_syntax,
};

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
    /// Adds the nearest edges to each local source of `result`, when `params` includes them.
    /// They are those the index holds; `edges` also asks the language engine for its own.
    /// A local source in a language for which no edges are made keeps none: nothing is read for
    /// it, and one line of the log names these languages.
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
        let names = LibraryNames::brief();
        let edges = Arc::clone(&names).shared_by(self.under_one_deadline(Box::pin(async {
            let deadline = self.request_deadline().await;
            let mut first = None::<BoxFuture<'_, Result<(), ToolFailure>>>;
            let mut others = Vec::<BoxFuture<'_, Result<(), ToolFailure>>>::new();
            let mut without_edges = BTreeSet::new();
            for entry in &mut result.symbols {
                for source in &mut entry.sources {
                    let local = match source.source.namespace() {
                        SourceNamespace::Local => true,
                        SourceNamespace::Stdlib => false,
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
        })));
        let attached = edges.await;
        names.log_pending("symbols");
        attached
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
    /// alone, has no outgoing direction, and the server log says why. `None` for a library source
    /// of which the global index gave no edges and which the project does not use.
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
        let mut outgoing = OutgoingEdges::default();
        let mut cursor: Option<String> = None;
        let library = source.namespace() == SourceNamespace::Stdlib;
        let mut held = None;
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
            let read = self.edges_page(edges, source, deadline, &mut held).await;
            let Json(EdgesResult { symbols, .. }) = match read {
                Ok(read) => read,
                // The edges of the pages before the failure are no count of all edges.
                Err(error) if library => {
                    incoming.clear();
                    outgoing = OutgoingEdges::default();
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
                            outgoing.add((edge.kind.0, edge.to), &edge.kinds, &edge.entries);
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
            let (mut group, _) = self
                .edge_group(request, source, outgoing.reached, library, deadline)
                .await?;
            if let Some(evidence) = &held {
                name_declarations(&mut group.items, &outgoing.written, &evidence.standard);
            }
            Some(group)
        } else {
            None
        };
        Ok(Some(SourceEdges { incoming, outgoing }))
    }

    /// Reads the edges of `source`: all at once for a source of the project, else the page
    /// `edges` names. The publication or the snapshot of the answer holds the files of the
    /// project, and their read must finish within `deadline`, as a global-index read must.
    /// `held` keeps what a read of the current tree answered from.
    ///
    /// # Errors
    ///
    /// Returns the failure of the read, or that `deadline` ended before the global index was
    /// asked.
    async fn edges_page(
        &self,
        edges: EdgesRequest,
        source: &SourceAddress,
        deadline: RequestDeadline,
        held: &mut Option<super::EdgeEvidence>,
    ) -> Result<Json<EdgesResult>, ToolFailure> {
        let at_hand = super::reads_project_files(edges.revision.as_ref(), source);
        if !at_hand && deadline.is_spent() {
            let step = "reading the edges";
            return Err(crate::server::deadline_failure("symbols", step, deadline));
        }
        Box::pin(self.read_edges_cut(edges, held, super::EdgeCut::Every)).await
    }

    /// The first edges of one direction in the order of `edges`: by kind, then edges whose
    /// symbol has a file in the project before the others, then address.
    ///
    /// The lookups are bounded, not only the output: at most [`EDGES_EXAMINED_MAX`] edges are
    /// placed by a lookup, in batches of one list each. In the files of the project the edges
    /// still to show are looked up before the rest of the first list, because most have a
    /// file. A project lookup reads the publication or snapshot within the request deadline.
    /// A library lookup ends with `deadline` and keeps unread edges without a place.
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
        let mut items = Vec::<(SourceEdge, Option<SourceAddress>)>::new();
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
                let mut asked = Vec::<SymbolAddress>::new();
                for ((_, symbol), _) in &batch[..allowed] {
                    if !asked.contains(symbol) {
                        asked.push(symbol.clone());
                    }
                }
                examined = examined.saturating_add(allowed);
                let located = if asked.is_empty() {
                    BTreeMap::new()
                } else {
                    let state = (request.revision.as_ref(), Some(near));
                    self.local_sources_of(state, &asked).await?
                };
                for (index, ((kind, symbol), target)) in batch.iter().enumerate() {
                    let (mut path, mut line) = located
                        .get(symbol)
                        .map_or((None, None), |sources| nearest_place(near, sources));
                    if library
                        && path.is_none()
                        && index < allowed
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
                    let item = SourceEdge {
                        kind: kind.clone(),
                        symbol: symbol.clone(),
                        path,
                        line,
                        release: None,
                    };
                    let placed = item.path.is_some();
                    ordered.push((item, target.clone()), placed);
                }
                if ordered.placed_len() >= wanted {
                    break;
                }
            }
            items.extend(ordered.into_ordered().take(wanted));
        }
        let items = if library {
            items.into_iter().map(|(item, _)| item).collect()
        } else {
            self.placed_in_release(items)
        };
        Ok((EdgeGroup { total, items }, examined))
    }

    /// `items`, each without a file in the project with the file, line and release the server
    /// holds for the source it reaches. This comes after the order is fixed.
    fn placed_in_release(
        &self,
        items: Vec<(SourceEdge, Option<SourceAddress>)>,
    ) -> Vec<SourceEdge> {
        let reached = items
            .iter()
            .filter(|(item, _)| item.path.is_none())
            .filter_map(|(_, target)| target.clone())
            .collect::<BTreeSet<_>>();
        let places = self.release_places(&reached);
        items
            .into_iter()
            .map(|(mut item, target)| {
                let place = target.and_then(|target| places.get(&target).cloned());
                if let Some(place) = place.filter(|_| item.path.is_none()) {
                    set_place(&mut item, place);
                }
                item
            })
            .collect()
    }

    /// The local sources of each of `symbols` (at most [`rift_protocol::symbol_read::SYMBOL_FQDNS_MAX`] distinct ones)
    /// with their files and lines, read in one request; a symbol that has none maps to none.
    /// They are those of the state of the files that a read of `source` at `revision` answers
    /// from: a commit or the staged files that the address of `source` names itself count as
    /// well. A submodule uses the selected child state and paths relative to the workspace.
    /// A symbol has no place
    /// when analysis published no usable declarations of it, and the server log says so.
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
        let revision = if let Some(revision) = revision {
            Some(revision.clone())
        } else {
            super::source_revision(source).map_err(super::super::read_failure)?
        };
        let git = crate::server::git_files(revision.as_ref());
        let named = super::git_state(source, git.as_ref());
        let revision = if named.as_ref().is_some_and(|state| state.cached) {
            Some(rift_protocol::revision::Revision::staged())
        } else {
            revision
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
        let read = async {
            if let Some(selection) = named {
                self.read_in_source_state(selection, move |reads, ended, _| {
                    super::candidate_read(
                        reads,
                        &lookup,
                        super::MissingSymbols::Places,
                        |_| rift_index::ProviderClaims::default(),
                        ended,
                    )
                })
                .await
            } else {
                Box::pin(self.read_held_symbols(lookup)).await
            }
        };
        let read = Box::pin(read).await;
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
                                    path: source.uri.selector("submodule").map_or_else(
                                        || path.clone(),
                                        |child| format!("{child}/{path}"),
                                    ),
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

/// The edges that leave a source, by kind and target.
#[derive(Default)]
struct OutgoingEdges {
    /// The source in a package or runtime release each edge reaches, when it is known.
    reached: BTreeMap<(String, SymbolAddress), Option<SourceAddress>>,
    /// The edges to library names the project writes, which the global index can name.
    written: BTreeSet<(String, SymbolAddress)>,
}

impl OutgoingEdges {
    /// Adds the edge `key` of the portable `kinds`, written at `entries`.
    fn add(&mut self, key: (String, SymbolAddress), kinds: &[EdgeKind], entries: &[EdgeEntry]) {
        let is_written = entries
            .iter()
            .any(|entry| names_by_syntax(entry.derivation, entry.target_source.as_ref(), kinds));
        if is_written {
            self.written.insert(key.clone());
        }
        let known = self.reached.entry(key).or_insert(None);
        if known.is_none() {
            *known = entries
                .iter()
                .filter_map(|entry| entry.target_source.clone())
                .find(|target| target.namespace() != SourceNamespace::Local);
        }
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

/// Gives each of `items` that is one of the library names in `written` the declaration
/// `standard` holds for it.
fn name_declarations(
    items: &mut [SourceEdge],
    written: &BTreeSet<(String, SymbolAddress)>,
    standard: &StandardTargets,
) {
    for item in items.iter_mut().filter(|item| item.path.is_none()) {
        if !written.contains(&(item.kind.clone(), item.symbol.clone())) {
            continue;
        }
        let Some((symbol, place)) = standard.shown_for(&item.symbol) else {
            continue;
        };
        item.symbol = symbol;
        if let Some(place) = place {
            set_place(item, place);
        }
    }
}

/// Gives `item` the file, line and release of its declaration.
fn set_place(item: &mut SourceEdge, place: ReleasePlace) {
    item.path = Some(place.path);
    item.line = place.line;
    item.release = Some(place.release);
}

/// The file and line of the source of a symbol in the file of `near`, else its first source;
/// none when it has none. A module spelled in two dialects is placed in the dialect of the
/// source whose edges are shown.
fn nearest_place(near: &SourceAddress, sources: &[PlacedSource]) -> (Option<String>, Option<u64>) {
    let nearest = match near.target() {
        SourceTarget::Path(_) => sources
            .iter()
            .find(|source| source.source.target() == near.target()),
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

    #[test]
    fn a_child_place_matches_the_source_target_before_its_workspace_path() {
        use rift_protocol::identity::SourceAddress;
        let source = |path: &str| {
            SourceAddress::parse(&format!(
                "rift://source?namespace=local&submodule=child&path={path}"
            ))
            .expect("child source")
        };
        let sources = [
            super::PlacedSource {
                source: source("index.js"),
                path: "child/index.js".into(),
                line: Some(2),
            },
            super::PlacedSource {
                source: source("index.ts"),
                path: "child/index.ts".into(),
                line: Some(3),
            },
        ];
        assert_eq!(
            super::nearest_place(&source("index.ts"), &sources),
            (Some("child/index.ts".into()), Some(3))
        );
    }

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
