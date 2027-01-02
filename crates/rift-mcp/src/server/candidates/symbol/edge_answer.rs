//! The answer of the `edges` tool: every edge of each symbol, grouped by the symbol at its
//! other end and paged in each direction on its own.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_protocol::identity::{SourceAddress, SourceNamespace, SymbolAddress};
use rift_protocol::mcp_edges::{
    EdgeAt, EdgeDirections, EdgeItem, EdgePage, EdgeWarning, EdgesParams, EdgesRequest,
    EdgesToolResult, SymbolEdges, SymbolEdgesResult,
};
use rift_protocol::read::{EdgeDerivation, TraversalDirection};
use rift_protocol::symbol_read::{
    SYMBOL_FQDNS_MAX, SYMBOL_MAX_RESULTS, SymbolFqdns, SymbolReadErrorContext,
    SymbolUnavailableReason,
};

use super::super::RiftMcp;
use super::edges_of_source::PlacedSource;
use crate::blocking::Late;
use crate::global::unnamed::LibraryNames;
use crate::output::Json;
use crate::server::candidates::graph_query::edges::targets::{
    ReleasePlace, StandardTargets, names_by_syntax,
};

/// The most continuation pages of edge entries one request reads, over all its symbols and
/// directions.
const EDGE_PAGES_MAX: usize = 4096;

/// The continuation pages one request may still read.
struct PageBudget {
    left: usize,
}

impl PageBudget {
    const fn per_request() -> Self {
        Self {
            left: EDGE_PAGES_MAX,
        }
    }

    /// Spends one page; false once the request has read its bound.
    const fn spend(&mut self) -> bool {
        match self.left.checked_sub(1) {
            Some(left) => {
                self.left = left;
                true
            }
            None => false,
        }
    }
}

/// Ends the request with the typed deadline failure once the shared deadline is spent.
fn within(deadline: crate::server::RequestDeadline) -> Result<(), super::super::ToolFailure> {
    if deadline.is_spent() {
        return Err(late_answer(Late::Working, deadline));
    }
    Ok(())
}

/// The failure of an answer whose edges were not read when `deadline` ended: `late` tells
/// whether a read of it still waited for a worker.
pub(super) fn late_answer(
    late: Late,
    deadline: crate::server::RequestDeadline,
) -> super::super::ToolFailure {
    match late {
        Late::Queued => {
            crate::server::deadline_failure("edges", "waiting for a free worker", deadline)
        }
        Late::Working => crate::server::deadline_failure("edges", "reading the edges", deadline),
    }
}

/// Whether a read of `source` at `revision` answers from the current tree, and not from the
/// files of a commit, the staged ones, or a submodule.
fn reads_current_tree(
    revision: Option<&rift_protocol::revision::Revision>,
    source: Option<&SourceAddress>,
) -> bool {
    let pinned = super::source_revision(source).ok().flatten();
    crate::server::git_files(revision.or(pinned.as_ref())).is_none()
        && super::git_state(source, None).is_none()
}

/// One edge as it groups: its kind, the symbol at the other end, and how it reaches that
/// symbol. All of it comes from the project and its language engines, so neither the edges nor
/// their order depend on the global index.
type EdgeKey = (String, String, Reached);

/// How an edge reaches the symbol at its other end.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Reached {
    /// By the name the project writes. The global index can name the declaration.
    Written,
    /// At a declaration without a known source.
    Declared,
    /// At this source.
    Source(String),
}

/// Adds `found` to `held`: a warning of a condition `held` already names keeps the larger
/// count of targets.
fn merge_library(held: &mut Vec<EdgeWarning>, found: Vec<EdgeWarning>) {
    for warning in found {
        if !held.iter_mut().any(|known| known.merge(&warning)) {
            held.push(warning);
        }
    }
}

fn merge_capabilities(
    library: &mut Vec<EdgeWarning>,
    warnings: &[rift_protocol::read::ReadWarning],
) {
    let unavailable = warnings
        .iter()
        .filter_map(|warning| match warning {
            rift_protocol::read::ReadWarning::CapabilityUnavailable { detail } => {
                Some(EdgeWarning::CapabilityUnavailable {
                    detail: detail.clone(),
                })
            }
            _ => None,
        })
        .collect();
    merge_library(library, unavailable);
}

/// The edges of one requested symbol, one group for each direction.
#[derive(Default)]
struct Groups {
    incoming: BTreeMap<EdgeKey, EdgeItem>,
    outgoing: BTreeMap<EdgeKey, EdgeItem>,
    /// The closest symbols when the address does not exist.
    closest: Option<Vec<SymbolAddress>>,
    /// The package or standard library whose declaration Rift cannot read.
    library: Option<rift_protocol::symbol_read::SymbolLibrary>,
    /// The file or folder of the address, when Rift cannot open it.
    unreadable: Option<rift_protocol::symbol_read::UnreadablePlace>,
    /// Whether the project uses the address without a declaration of it.
    undeclared: bool,
}

impl Groups {
    /// Keeps what `read` says about the address itself.
    fn note(&mut self, read: &SymbolEdgesResult) {
        if read
            .candidates
            .iter()
            .any(|candidate| candidate.sources.is_empty())
        {
            self.undeclared = true;
            self.library.clone_from(&read.library);
            self.closest = None;
            self.unreadable.clone_from(&read.unreadable);
        } else if read.pagination.total == 0 && !self.undeclared {
            self.library.clone_from(&read.library);
            self.unreadable.clone_from(&read.unreadable);
            let is_missing = read.library.is_none() && read.unreadable.is_none();
            self.closest = is_missing.then(|| read.closest.clone());
        }
    }

    fn of(&mut self, direction: TraversalDirection) -> &mut BTreeMap<EdgeKey, EdgeItem> {
        match direction {
            TraversalDirection::In => &mut self.incoming,
            TraversalDirection::Out => &mut self.outgoing,
        }
    }
}

/// One edge of a page, with how it reaches the symbol at its other end.
#[derive(Clone, Debug)]
struct EdgeRow {
    item: EdgeItem,
    reached: Reached,
    /// The source in a package or runtime release the edge reaches.
    declared: Option<SourceAddress>,
}

impl EdgeRow {
    fn new(reached: Reached, item: EdgeItem) -> Self {
        let declared = item
            .target
            .clone()
            .filter(|target| target.namespace() != SourceNamespace::Local);
        Self {
            item,
            reached,
            declared,
        }
    }
}

/// Refuses a page or an entry count the tool does not accept, before the internal reads
/// replace them.
fn accept_paging(params: &EdgesParams) -> Result<(), super::super::ToolFailure> {
    rift_protocol::symbol_read::check_page(params.page, params.max_results)
        .map_err(super::super::read_failure)
}

impl RiftMcp {
    /// Reads every edge of each requested symbol and pages each direction by `params`.
    ///
    /// The answer waits for library names as [`LibraryNames`] says.
    pub(in crate::server) async fn edges_answer(
        &self,
        request: EdgesRequest,
        params: &EdgesParams,
    ) -> Result<EdgesToolResult, super::super::ToolFailure> {
        accept_paging(params)?;
        let names = LibraryNames::brief();
        let read = self.answered_from_one_tree("edges", || {
            Box::pin(async {
                let deadline = self.request_deadline().await;
                // Its named type ends the chain of futures the compiler follows to show that
                // the request can move between threads.
                let answer: futures_util::future::BoxFuture<'_, _> =
                    Box::pin(self.edges_in_deadline(request.clone(), params));
                super::EdgeCut::Answer.read_by(deadline, answer).await?
            })
        });
        let answer = Arc::clone(&names).shared_by(read).await?;
        names.log_pending("edges");
        Ok(answer)
    }

    /// The body of [`Self::edges_answer`], run under the one deadline and over the one
    /// publication every read of the request shares.
    async fn edges_in_deadline(
        &self,
        request: EdgesRequest,
        params: &EdgesParams,
    ) -> Result<EdgesToolResult, super::super::ToolFailure> {
        let deadline = self.request_deadline().await;
        let mut budget = PageBudget::per_request();
        let mut warnings = Vec::new();
        let mut library = Vec::<EdgeWarning>::new();
        let names = request.fqdn.as_slice();
        let mut groups = names.iter().map(|_| Groups::default()).collect::<Vec<_>>();
        let mut standard = StandardTargets::default();
        // Each direction reads on its own, so an edge that is both incoming and outgoing,
        // such as a recursive call, stays in both groups.
        for direction in request.directions() {
            // One request reads the list. A symbol whose edges need more pages continues
            // alone, because a continuation belongs to one symbol.
            within(deadline)?;
            let mut first = request.clone();
            first.direction = Some(direction);
            first.page = 1;
            first.max_results = SYMBOL_MAX_RESULTS;
            first.edge_cursor = None;
            // A read of the project gives every edge at once and leaves its evidence here. Only a
            // release has more pages.
            let mut held = None;
            let Json(mut answer) = Box::pin(self.read_edges_held(first, &mut held)).await?;
            warnings.append(&mut answer.warnings);
            merge_library(&mut library, answer.library);
            for ((symbol, read), group) in names.iter().zip(answer.symbols).zip(&mut groups) {
                group.note(&read);
                let mut cursor = collect(read, direction, group.of(direction));
                while let Some(next) = next_continuation(&mut budget, cursor.take())? {
                    within(deadline)?;
                    let mut more = request.clone();
                    more.direction = Some(direction);
                    more.fqdn = SymbolFqdns::new(vec![symbol.clone()]).map_err(|error| {
                        super::super::read_failure(
                            rift_error::errors::server::read_invalid()
                                .field("symbol")
                                .violation(error.to_string())
                                .error(),
                        )
                    })?;
                    more.page = 1;
                    more.max_results = SYMBOL_MAX_RESULTS;
                    more.edge_cursor = Some(next);
                    let Json(mut answer) = Box::pin(self.read_edges_held(more, &mut held)).await?;
                    warnings.append(&mut answer.warnings);
                    merge_library(&mut library, answer.library);
                    for read in answer.symbols {
                        cursor = collect(read, direction, group.of(direction));
                    }
                }
            }
            if direction == TraversalDirection::Out
                && let Some(evidence) = held
            {
                standard = evidence.standard;
            }
        }
        let directions = request.directions();
        let mut symbols = Vec::new();
        for (symbol, mut group) in names.iter().zip(groups) {
            let closest = group.closest.take();
            let (incoming, pages_in) = if directions.contains(&TraversalDirection::In) {
                let (page, pages) = self
                    .edge_page(&request, params, (group.incoming, &standard), deadline)
                    .await?;
                (Some(page), pages)
            } else {
                (None, 1)
            };
            let (outgoing, pages_out) = if directions.contains(&TraversalDirection::Out) {
                let (page, pages) = self
                    .edge_page(&request, params, (group.outgoing, &standard), deadline)
                    .await?;
                (Some(page), pages)
            } else {
                (None, 1)
            };
            symbols.push(SymbolEdges {
                symbol: symbol.clone(),
                edges: EdgeDirections { incoming, outgoing },
                closest,
                library: group.library,
                unreadable: group.unreadable,
                undeclared: group.undeclared,
                page: params.page,
                pages: pages_in.max(pages_out),
            });
        }
        merge_capabilities(&mut library, &warnings);
        within(deadline)?;
        let answer = EdgesToolResult {
            context: None,
            symbols,
            warnings: library,
            logged: warnings,
        };
        super::retained::remember_edges(&answer);
        Ok(answer)
    }

    /// The items of `rows` without a file in the project, each with what `standard` and earlier
    /// reads hold of its declaration in a package or runtime release. This comes after the
    /// order and the page are fixed.
    fn shown_items(&self, rows: Vec<EdgeRow>, standard: &StandardTargets) -> Vec<EdgeItem> {
        let declared = rows
            .iter()
            .filter(|row| row.item.path.is_none())
            .filter_map(|row| row.declared.clone())
            .collect::<BTreeSet<_>>();
        let places = self.release_places(&declared);
        rows.into_iter()
            .map(|mut row| {
                if row.item.path.is_some() {
                    return row.item;
                }
                if row.reached == Reached::Written {
                    name_declaration(&mut row.item, standard);
                } else if let Some(place) = row.declared.and_then(|at| places.get(&at).cloned()) {
                    set_place(&mut row.item, place);
                }
                row.item
            })
            .collect()
    }

    /// The page `params` names of the edges of one direction, each with the place of the
    /// symbol at its other end, and the number of pages the direction needs. Edges order by
    /// kind, then symbols with a file in the project before the others, then the address the
    /// project writes.
    ///
    /// Only the places of the page are read: a kind before the page is skipped by its count,
    /// and a kind that holds the page reads symbols in address order until enough have a file.
    async fn edge_page(
        &self,
        request: &EdgesRequest,
        params: &EdgesParams,
        (edges, standard): (BTreeMap<EdgeKey, EdgeItem>, &StandardTargets),
        deadline: crate::server::RequestDeadline,
    ) -> Result<(EdgePage, u64), super::super::ToolFailure> {
        let total = u64::try_from(edges.len()).unwrap_or(u64::MAX);
        let per_page = params.max_results.max(1);
        let skip = params.page.saturating_sub(1).saturating_mul(per_page);
        let mut left_to_skip = usize::try_from(skip).unwrap_or(usize::MAX);
        let mut left_to_take = usize::try_from(per_page).unwrap_or(usize::MAX);
        let mut items = Vec::new();
        let mut located = BTreeMap::<SymbolAddress, Vec<PlacedSource>>::new();
        let mut kinds = Vec::<Vec<EdgeRow>>::new();
        for ((_, _, reached), item) in edges {
            let row = EdgeRow::new(reached, item);
            match kinds.last_mut() {
                Some(kind)
                    if kind
                        .first()
                        .is_some_and(|first| first.item.kind == row.item.kind) =>
                {
                    kind.push(row);
                }
                _ => kinds.push(vec![row]),
            }
        }
        for mut kind in kinds {
            if left_to_take == 0 {
                break;
            }
            if left_to_skip >= kind.len() {
                left_to_skip -= kind.len();
                continue;
            }
            if !request.context.is_local() {
                let taken = kind.into_iter().skip(left_to_skip).take(left_to_take);
                items.extend(taken.map(|row| row.item));
                left_to_take = per_page_left(per_page, items.len());
                left_to_skip = 0;
                continue;
            }
            kind.sort_by(|left, right| left.item.symbol.cmp(&right.item.symbol));
            let wanted = left_to_skip.saturating_add(left_to_take);
            let mut ordered = PlacedFirst::default();
            // The places of a kind come in batched reads of one list each, in address order,
            // and stop once the page is filled.
            let mut batches = kind.chunks(SYMBOL_FQDNS_MAX);
            for batch in batches.by_ref() {
                let missing = unlocated(batch, &located);
                if !missing.is_empty() {
                    within(deadline)?;
                    let state = (request.revision.as_ref(), request.source.as_ref());
                    let places = Box::pin(self.local_sources_of(state, &missing));
                    // The snapshot of a commit goes to the next question, so its build is
                    // never dropped.
                    let places = if reads_current_tree(state.0, state.1) {
                        crate::blocking::answered_by(deadline.at(), places)
                            .await
                            .map_err(|late| late_answer(late, deadline))?
                    } else {
                        places.await
                    };
                    located.extend(places?);
                }
                for row in batch {
                    let mut row = row.clone();
                    if let Some(sources) = located.get(&row.item.symbol) {
                        place(&mut row.item, sources);
                    }
                    let is_placed = row.item.path.is_some();
                    ordered.push(row, is_placed);
                }
                if ordered.placed_len() >= wanted {
                    break;
                }
            }
            for row in batches.flatten() {
                ordered.push(row.clone(), false);
            }
            let taken = ordered
                .into_ordered()
                .skip(left_to_skip)
                .take(left_to_take)
                .collect::<Vec<_>>();
            items.extend(self.shown_items(taken, standard));
            left_to_take = per_page_left(per_page, items.len());
            left_to_skip = 0;
        }
        within(deadline)?;
        Ok((
            EdgePage {
                total,
                first: (params.page > 1 && !items.is_empty()).then(|| skip.saturating_add(1)),
                items,
            },
            total.div_ceil(per_page).max(1),
        ))
    }
}

/// The edges of one kind in the order every answer shows them: those with a place first,
/// then those without, each group in the order they were pushed (address order). `edges` and
/// the edges a source of `symbols` shows both order through it.
#[derive(Debug)]
pub(in crate::server) struct PlacedFirst<T> {
    placed: Vec<T>,
    unplaced: Vec<T>,
}

impl<T> Default for PlacedFirst<T> {
    fn default() -> Self {
        Self {
            placed: Vec::new(),
            unplaced: Vec::new(),
        }
    }
}

impl<T> PlacedFirst<T> {
    /// Adds `item` after those already added of its group.
    pub(in crate::server) fn push(&mut self, item: T, placed: bool) {
        if placed {
            self.placed.push(item);
        } else {
            self.unplaced.push(item);
        }
    }

    /// How many items with a place were added.
    pub(in crate::server) const fn placed_len(&self) -> usize {
        self.placed.len()
    }

    /// The items with a place, then those without.
    pub(in crate::server) fn into_ordered(self) -> impl Iterator<Item = T> {
        self.placed.into_iter().chain(self.unplaced)
    }
}

/// Gives `item`, a library name the project writes, the declaration `standard` holds for it.
fn name_declaration(item: &mut EdgeItem, standard: &StandardTargets) {
    let Some((symbol, place)) = standard.shown_for(&item.symbol) else {
        return;
    };
    item.symbol = symbol;
    for at in &mut item.at {
        at.derivation = EdgeDerivation::Resolution;
    }
    if let Some(place) = place {
        set_place(item, place);
    }
}

/// Gives `item` the file, line and release of its declaration.
fn set_place(item: &mut EdgeItem, place: ReleasePlace) {
    item.path = Some(place.path);
    item.line = place.line;
    item.release = Some(place.release);
    item.target = None;
}

/// The entries a page of `per_page` still takes after `taken`.
fn per_page_left(per_page: u64, taken: usize) -> usize {
    usize::try_from(per_page)
        .unwrap_or(usize::MAX)
        .saturating_sub(taken)
}

/// The distinct symbols of `batch` whose places are not read yet.
fn unlocated(
    batch: &[EdgeRow],
    located: &BTreeMap<SymbolAddress, Vec<PlacedSource>>,
) -> Vec<SymbolAddress> {
    let mut missing = Vec::<SymbolAddress>::new();
    for symbol in batch.iter().map(|row| &row.item.symbol) {
        if !located.contains_key(symbol) && !missing.contains(symbol) {
            missing.push(symbol.clone());
        }
    }
    missing
}

/// The continuation to read next, or the typed bound failure when one remains and the
/// request has read its page bound: omitted edges would otherwise pass for absent ones.
fn next_continuation(
    budget: &mut PageBudget,
    cursor: Option<String>,
) -> Result<Option<String>, super::super::ToolFailure> {
    match cursor {
        Some(_) if !budget.spend() => Err(super::super::read_failure(
            SymbolUnavailableReason::ResultBound.read_error(
                "edges",
                &SymbolReadErrorContext::new("symbol").bounded_by("symbol"),
            ),
        )),
        next => Ok(next),
    }
}

/// Adds the edges of one symbol's answer to the group of `direction`; returns the
/// continuation.
fn collect(
    read: SymbolEdgesResult,
    direction: TraversalDirection,
    group: &mut BTreeMap<EdgeKey, EdgeItem>,
) -> Option<String> {
    let reaching = direction == TraversalDirection::In;
    for candidate in read.candidates {
        let declared = !candidate.sources.is_empty();
        for edge in candidate.edges {
            // A read keeps every claim at a use that reaches the symbol, so a claim can reach
            // another one: the name of an overriding method is where its class `contains` it
            // and where it `overrides` the base method. Such an edge belongs to its own target.
            // Without a declaration every edge is a use of the symbol, by its address or by
            // the name the project writes for it.
            if reaching && declared && edge.to != read.fqdn {
                continue;
            }
            let other = if reaching {
                edge.from_symbol.clone().unwrap_or_else(|| edge.to.clone())
            } else {
                edge.to.clone()
            };
            for entry in edge.entries {
                let target = if reaching {
                    Some(edge.from.clone())
                } else {
                    entry.target_source.clone()
                };
                let reached = match &target {
                    Some(target) => Reached::Source(target.to_string()),
                    None if names_by_syntax(entry.derivation, None, &edge.kinds) => {
                        Reached::Written
                    }
                    None => Reached::Declared,
                };
                let key = (edge.kind.0.clone(), other.to_string(), reached);
                let item = group.entry(key).or_insert_with(|| EdgeItem {
                    kind: edge.kind.0.clone(),
                    symbol: other.clone(),
                    path: None,
                    line: None,
                    release: None,
                    target,
                    at: Vec::new(),
                    providers: BTreeSet::new(),
                });
                // An occurrence in the file of `from` is addressed by its own range.
                let source = entry.source.clone().unwrap_or_else(|| {
                    entry
                        .range
                        .and_then(|range| edge.from.with_range(range).ok())
                        .unwrap_or_else(|| edge.from.clone())
                });
                let at = EdgeAt {
                    source,
                    line: entry.line,
                    derivation: entry.derivation,
                };
                if !item.at.contains(&at) {
                    item.at.push(at);
                }
                item.providers.extend(edge.providers.iter().copied());
            }
        }
    }
    read.next_cursor
}

/// Sets the place of the other symbol of `item`: its one source, or the source the edge
/// reaches when the symbol has several. The `target` stays only for several sources.
fn place(item: &mut EdgeItem, sources: &[PlacedSource]) {
    let reached = item.target.as_ref().and_then(|target| {
        sources.iter().find(|source| {
            source.source.target() == target.target() && source.source.range() == target.range()
        })
    });
    let chosen = match sources {
        [] => None,
        [only] => {
            item.target = None;
            Some(only)
        }
        [first, ..] => reached.or(Some(first)),
    };
    if sources.is_empty() {
        item.target = None;
    }
    if let Some(chosen) = chosen {
        item.path = Some(chosen.path.clone());
        item.line = chosen.line;
        if sources.len() > 1 && reached.is_some() {
            item.target = Some(chosen.source.clone());
        }
    }
    item.at.sort_by(|left, right| {
        (left.source.to_string(), left.line).cmp(&(right.source.to_string(), right.line))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::identity::SourceAddress;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const APP: &str = "rift://source?namespace=local&path=src/App.java#100-300";
    const FIRST: &str = "rift://source?namespace=local&path=src/Parser.java#400-520";
    const SECOND: &str = "rift://source?namespace=local&path=src/Parser.java#530-640";

    fn placed(address: &str, line: u64) -> Result<PlacedSource, Box<dyn std::error::Error>> {
        Ok(PlacedSource {
            source: SourceAddress::parse(address)?,
            path: "src/Parser.java".to_owned(),
            line: Some(line),
        })
    }

    /// `run` calls the overload `parse(String)` on line 12 and `parse(int)` on line 14.
    fn overload_calls() -> Result<SymbolEdgesResult, Box<dyn std::error::Error>> {
        Ok(serde_json::from_value(serde_json::json!({
                "fqdn": "rift://symbol/java/app/App#run",
                "candidates": [{"sources": [APP], "edges": [{
                    "from": APP,
                    "to": "rift://symbol/java/app/Parser#parse",
                    "kind": "calls", "kinds": ["calls"],
                    "entries": [
                        {"range": {"start": 150, "end": 160}, "line": 12, "derivation": "resolution", "target_source": FIRST},
                        {"range": {"start": 190, "end": 200}, "line": 14, "derivation": "resolution", "target_source": SECOND}
                    ]
                }]}],
                "pagination": {"page": 1, "pages": 1, "max_results": 10000, "total": 1}
        }))?)
    }

    #[test]
    fn overloads_are_separate_edges_that_each_name_the_source_they_reach() -> TestResult {
        let mut outgoing = BTreeMap::new();
        assert_eq!(
            collect(overload_calls()?, TraversalDirection::Out, &mut outgoing),
            None
        );
        assert_eq!(outgoing.len(), 2);
        let sources = [placed(FIRST, 30)?, placed(SECOND, 41)?];
        let mut items = outgoing.into_values().collect::<Vec<_>>();
        for item in &mut items {
            place(item, &sources);
        }
        let reached = items
            .iter()
            .map(|item| {
                (
                    item.target.as_ref().map(ToString::to_string),
                    item.line,
                    item.at.iter().map(|at| at.line).collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reached,
            [
                (Some(FIRST.to_owned()), Some(30), vec![Some(12)]),
                (Some(SECOND.to_owned()), Some(41), vec![Some(14)]),
            ]
        );
        Ok(())
    }

    #[test]
    fn a_symbol_with_one_source_keeps_one_edge_without_a_target() -> TestResult {
        let mut outgoing = BTreeMap::new();
        collect(overload_calls()?, TraversalDirection::Out, &mut outgoing);
        let mut item = outgoing.into_values().next().ok_or("an edge")?;
        place(&mut item, &[placed(FIRST, 30)?]);
        assert_eq!(
            (item.target, item.path.as_deref(), item.line),
            (None, Some("src/Parser.java"), Some(30))
        );
        let mut library = outgoing_item()?;
        place(&mut library, &[]);
        assert_eq!(
            (library.target, library.path, library.line),
            (None, None, None)
        );
        Ok(())
    }

    fn outgoing_item() -> Result<EdgeItem, Box<dyn std::error::Error>> {
        let mut outgoing = BTreeMap::new();
        collect(overload_calls()?, TraversalDirection::Out, &mut outgoing);
        Ok(outgoing.into_values().next().ok_or("an edge")?)
    }

    #[test]
    fn an_incoming_edge_names_the_source_of_its_caller() -> TestResult {
        let answer: SymbolEdgesResult = serde_json::from_value(serde_json::json!({
                "fqdn": "rift://symbol/java/app/Parser#parse",
                "candidates": [{"sources": [FIRST], "edges": [{
                    "from": APP,
                    "from_symbol": "rift://symbol/java/app/App#run",
                    "to": "rift://symbol/java/app/Parser#parse",
                    "providers": ["static"],
                    "kind": "calls", "kinds": ["calls"],
                    "entries": [{"range": {"start": 150, "end": 160}, "line": 12, "derivation": "resolution", "target_source": FIRST}]
                }]}],
                "pagination": {"page": 1, "pages": 1, "max_results": 10000, "total": 1}
        }))?;
        let mut incoming = BTreeMap::new();
        collect(answer, TraversalDirection::In, &mut incoming);
        let item = incoming.into_values().next().ok_or("an edge")?;
        assert_eq!(item.symbol.as_str(), "rift://symbol/java/app/App#run");
        assert_eq!(
            item.target.map(|target| target.to_string()),
            Some(APP.to_owned())
        );
        assert_eq!(item.providers.len(), 1);
        Ok(())
    }

    #[test]
    fn an_occurrence_keeps_its_own_range_and_two_calls_on_one_line_stay_apart() -> TestResult {
        let answer: SymbolEdgesResult = serde_json::from_value(serde_json::json!({
                "fqdn": "rift://symbol/java/app/App#run",
                "candidates": [{"sources": [APP], "edges": [{
                    "from": APP,
                    "to": "rift://symbol/java/app/Parser#parse",
                    "kind": "calls", "kinds": ["calls"],
                    "entries": [
                        {"range": {"start": 150, "end": 160}, "line": 12, "derivation": "resolution"},
                        {"range": {"start": 162, "end": 172}, "line": 12, "derivation": "resolution"}
                    ]
                }]}],
                "pagination": {"page": 1, "pages": 1, "max_results": 10000, "total": 1}
        }))?;
        let mut outgoing = BTreeMap::new();
        collect(answer, TraversalDirection::Out, &mut outgoing);
        let item = outgoing.into_values().next().ok_or("an edge")?;
        let at = item
            .at
            .iter()
            .map(|at| at.source.to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            at,
            [
                "rift://source?namespace=local&path=src/App.java#150-160",
                "rift://source?namespace=local&path=src/App.java#162-172"
            ]
        );
        Ok(())
    }

    #[test]
    fn a_recursive_edge_stays_in_both_directions() -> TestResult {
        let read = |from_symbol: Option<&str>| -> Result<SymbolEdgesResult, serde_json::Error> {
            serde_json::from_value(serde_json::json!({
                "fqdn": "rift://symbol/java/app/App#run",
                "candidates": [{"sources": [APP], "edges": [{
                    "from": APP,
                    "from_symbol": from_symbol,
                    "to": "rift://symbol/java/app/App#run",
                    "kind": "calls", "kinds": ["calls"],
                    "entries": [{"range": {"start": 150, "end": 160}, "line": 12, "derivation": "resolution", "target_source": APP}]
                }]}],
                "pagination": {"page": 1, "pages": 1, "max_results": 10000, "total": 1}
            }))
        };
        let mut groups = Groups::default();
        collect(
            read(Some("rift://symbol/java/app/App#run"))?,
            TraversalDirection::In,
            groups.of(TraversalDirection::In),
        );
        collect(
            read(None)?,
            TraversalDirection::Out,
            groups.of(TraversalDirection::Out),
        );
        assert_eq!((groups.incoming.len(), groups.outgoing.len()), (1, 1));
        Ok(())
    }

    #[test]
    fn placed_edges_come_before_unplaced_ones_in_push_order() {
        let mut ordered = PlacedFirst::default();
        for (name, placed) in [("a", false), ("b", true), ("c", false), ("d", true)] {
            ordered.push(name, placed);
        }
        assert_eq!(ordered.placed_len(), 2);
        assert_eq!(
            ordered.into_ordered().collect::<Vec<_>>(),
            ["b", "d", "a", "c"]
        );
    }

    #[test]
    fn paging_arguments_outside_the_bounds_are_refused() -> TestResult {
        let params = |page: u64, max_results: u64| -> Result<EdgesParams, serde_json::Error> {
            serde_json::from_value(serde_json::json!({
                "symbol": "rift://symbol/java/app/App#run",
                "page": page,
                "max_results": max_results
            }))
        };
        assert!(accept_paging(&params(1, 10)?).is_ok());
        assert!(accept_paging(&params(0, 10)?).is_err());
        assert!(accept_paging(&params(1, 0)?).is_err());
        assert!(accept_paging(&params(1, SYMBOL_MAX_RESULTS + 1)?).is_err());
        Ok(())
    }

    #[test]
    fn symbols_with_more_continuation_pages_than_the_bound_fail_together() -> TestResult {
        let mut budget = PageBudget::per_request();
        let mut read = 0;
        let mut failed = false;
        'symbols: for _ in 0..3 {
            // Each symbol has more continuation pages than one request may read.
            for _ in 0..EDGE_PAGES_MAX + 10 {
                if next_continuation(&mut budget, Some("next".to_owned())).is_err() {
                    failed = true;
                    break 'symbols;
                }
                read += 1;
            }
        }
        assert_eq!((read, failed), (EDGE_PAGES_MAX, true));
        assert_eq!(next_continuation(&mut budget, None)?, None);
        Ok(())
    }

    #[test]
    fn the_places_of_many_symbols_are_read_in_batches_of_the_list_bound() -> TestResult {
        let items = (0..250)
            .map(|index| {
                let item = EdgeItem {
                    kind: "calls".to_owned(),
                    symbol: SymbolAddress::parse(&format!(
                        "rift://symbol/java/app/Parser#parse{index:03}"
                    ))?,
                    path: None,
                    line: None,
                    release: None,
                    target: None,
                    at: Vec::new(),
                    providers: BTreeSet::new(),
                };
                Ok(EdgeRow::new(Reached::Declared, item))
            })
            .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?;
        let mut located = BTreeMap::new();
        let mut reads = 0;
        for batch in items.chunks(SYMBOL_FQDNS_MAX) {
            let missing = unlocated(batch, &located);
            assert!(missing.len() <= SYMBOL_FQDNS_MAX);
            reads += 1;
            located.extend(missing.into_iter().map(|symbol| (symbol, Vec::new())));
        }
        assert_eq!(reads, 3);
        assert!(unlocated(&items, &located).is_empty());
        Ok(())
    }

    /// The files of the symbols on a page are looked up until the deadline, also while no
    /// worker is free for the lookup.
    #[tokio::test]
    async fn a_page_whose_places_wait_for_a_worker_is_refused_at_the_deadline() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        let source = "export function known() {}\n";
        std::fs::write(directory.path().join("index.ts"), source)?;
        let limits = rift_index::WorkspaceIndexLimits::default();
        let server = RiftMcp::build_settled_unwatched(directory.path(), limits).await?;
        let known = "rift://symbol/typescript/index#known";
        let request: EdgesRequest = serde_json::from_value(serde_json::json!({"fqdn": known}))?;
        let params: EdgesParams = serde_json::from_value(serde_json::json!({"symbol": known}))?;
        let item = EdgeItem {
            kind: "calls".to_owned(),
            symbol: SymbolAddress::parse(known)?,
            path: None,
            line: None,
            release: None,
            target: None,
            at: Vec::new(),
            providers: BTreeSet::new(),
        };
        let key = (item.kind.clone(), known.to_owned(), Reached::Declared);
        let edges = BTreeMap::from([(key, item)]);
        let standard = StandardTargets::default();
        let page = |seconds| {
            let budget = std::time::Duration::from_secs(seconds);
            let deadline = crate::server::RequestDeadline::starting(budget);
            Box::pin(server.edge_page(&request, &params, (edges.clone(), &standard), deadline))
        };
        let (answered, _) = page(30).await?;
        assert_eq!(answered.items[0].path.as_deref(), Some("index.ts"));

        let workers = u32::try_from(server.lanes.read.rayon_pool.current_num_threads())?;
        let operations = Arc::clone(&server.lanes.read.operations);
        let _busy = operations.acquire_many_owned(workers).await?;
        let limit = std::time::Duration::from_secs(10);
        let refused = tokio::time::timeout(limit, page(1)).await?.err();
        let refused = format!("{:?}", refused.ok_or("a refusal at the deadline")?);
        let expected = "cannot complete edges now: detail waiting for a free worker did not finish within 1000ms";
        assert!(refused.contains(expected), "{refused}");
        Ok(())
    }

    /// Only a lookup in the current tree ends at the deadline: a snapshot of other files is
    /// built to its end.
    #[test]
    fn a_commit_the_staged_files_and_a_submodule_are_not_the_current_tree() -> TestResult {
        let local = "rift://source?namespace=local";
        for (revision, source, current) in [
            (None, None, true),
            (None, Some("&path=index.ts"), true),
            (Some("HEAD"), None, false),
            (Some("HEAD"), Some("&path=index.ts"), false),
            (None, Some("&revision=HEAD&path=index.ts"), false),
            (None, Some("&cached=true&path=index.ts"), false),
            (None, Some("&submodule=vendor/lib&path=index.ts"), false),
        ] {
            let source = source.map(|rest| SourceAddress::parse(&format!("{local}{rest}")));
            let source = source.transpose()?;
            let revision = revision.map(rift_protocol::revision::Revision::parse);
            let revision = revision.transpose()?;
            let read = reads_current_tree(revision.as_ref(), source.as_ref());
            assert_eq!(read, current, "{revision:?} {source:?}");
        }
        let staged = rift_protocol::revision::Revision::staged();
        assert!(!reads_current_tree(Some(&staged), None));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_spent_deadline_ends_the_request_with_the_typed_failure() {
        let deadline = crate::server::RequestDeadline::starting(std::time::Duration::from_secs(1));
        assert!(within(deadline).is_ok());
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let failure = within(deadline).expect_err("a spent deadline fails");
        let failure = format!("{failure:?}");
        for expected in [
            "cannot complete edges now",
            "reading the edges did not finish within 1000ms",
        ] {
            assert!(failure.contains(expected), "{expected}: {failure}");
        }
    }
}
