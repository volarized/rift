//! Optional sections of an exact symbol read, and the edges of one symbol.

use std::collections::{BTreeMap, BTreeSet};

use rift_cloud_client::{GlobalClient, edges::EdgeReadLimits};
use rift_error::RiftError;
use rift_protocol::edge_read::{
    EdgeInclude, EdgeRecord, EdgeSearchPage, EdgeSearchRequest, EdgeSearchResult, EdgeSelection,
};
use rift_protocol::identity::{Registry, ReleaseOrigin, SymbolNamespace};
use rift_protocol::mcp_edges::{SYMBOL_EDGES_MAX, SymbolEdge, SymbolEdges};
use rift_protocol::mcp_facets::SymbolFacets;
use rift_protocol::mcp_symbol::{
    FACET_EDGES_SHOWN_MAX, FacetEdge, FacetEdges, FoundSymbol, SymbolFacet, SymbolResult,
    SymbolSection, SymbolSections,
};
use rift_protocol::read::{
    ExactKind, FACETS_DECLARATIONS_MAX, FACETS_SOURCE_BYTES_MAX, FacetsParams, PackageIdentity,
    ProjectPath, RuntimeIdentity, SourceExcerpt, SourceUnitId, SourceUnitSpan, SymbolFqdn,
    SymbolHistory, SymbolInclude, TextRange, TraversalDirection,
};
use rift_protocol::revision::{Revision, RevisionPoint};
use rift_protocol::symbol_read::{
    CapturedViewId, ExactSymbolParams, ExactSymbolResult, ExactSymbolsParams, SYMBOL_FQDNS_MAX,
    SymbolFqdns,
};
use rift_server::ReadService;

use super::{super::ToolFailure, within_deadline};
use crate::server::RequestDeadline;

/// Most declaration pages read when the accepted facets page is smaller than the symbol page.
const SOURCE_PAGES_MAX: usize = 64;

pub(super) fn project_symbol(
    reads: &ReadService,
    params: &ExactSymbolParams,
    sections: &SymbolSections,
    publication_ready: bool,
    verified_current: bool,
) -> Result<SymbolResult, RiftError> {
    let exact = reads.exact_symbol_in_publication(params, publication_ready, verified_current)?;
    let mut answer = SymbolResult::from_exact(exact, sections);
    if let SymbolResult::Found(found) = &mut answer {
        if sections.contains(&SymbolSection::Source) {
            project_sources(reads, &mut found.declarations);
        }
        project_facet_edges(reads, params, &mut found.declarations);
        if sections.contains(&SymbolSection::History) {
            found.history = match reads.exact_symbol_history(&params.fqdn) {
                Ok(history) => history,
                Err(error) => {
                    section_warning("history", &error.to_string());
                    None
                }
            };
        }
    }
    Ok(answer)
}

/// The edges of `fqdn` in the project tree `reads` serves, at the `revision` the request
/// names, if any.
pub(super) fn project_symbol_edges(
    reads: &ReadService,
    id: &SymbolFqdn,
    revision: Option<&Revision>,
) -> Result<SymbolEdges, RiftError> {
    let exact = ExactSymbolParams {
        fqdn: id.clone(),
        registry: None,
        include: SymbolInclude::default(),
        revision: revision.cloned(),
        page: 1,
        max_results: 1,
    };
    Ok(match reads.exact_symbol(&exact, true)? {
        ExactSymbolResult::Found { revision, .. } => SymbolEdges::Found {
            fqdn: id.clone(),
            revision,
            origin: None,
            edges: project_edges(reads, id),
            warnings: Vec::new(),
        },
        ExactSymbolResult::Missing {
            revision, origin, ..
        } => SymbolEdges::Missing {
            fqdn: id.clone(),
            revision,
            origin,
            warnings: Vec::new(),
        },
        ExactSymbolResult::Unavailable {
            revision, reason, ..
        } => SymbolEdges::Unavailable {
            fqdn: id.clone(),
            revision,
            reason,
            warnings: Vec::new(),
        },
    })
}

fn project_sources(reads: &ReadService, declarations: &mut [SymbolFacet]) {
    let mut remaining = FACETS_SOURCE_BYTES_MAX;
    let mut omitted = false;
    for declaration in declarations {
        let binding = &declaration.binding;
        declaration.source = binding.path.as_ref().and_then(|path| {
            let text = reads.declaration_source(binding)?;
            excerpt(
                SourceUnitId::project(&path.0),
                &binding.range,
                text,
                &mut remaining,
            )
        });
        omitted |= declaration.source.is_none();
    }
    if omitted {
        section_warning(
            "source",
            "some declaration source was unavailable within the source byte bound",
        );
    }
}

fn excerpt(
    unit: SourceUnitId,
    range: &TextRange,
    text: &str,
    remaining: &mut u64,
) -> Option<SourceExcerpt> {
    *remaining = remaining.checked_sub(u64::try_from(text.len()).ok()?)?;
    Some(SourceExcerpt {
        span: SourceUnitSpan {
            unit,
            range: range.clone(),
        },
        text: text.to_owned(),
    })
}

type EdgeEndpoint<'a> = (TraversalDirection, &'a str, &'a str);

fn adjacent_records<'a, T>(
    incoming: &'a [T],
    outgoing: &'a [T],
) -> impl Iterator<Item = (TraversalDirection, &'a T)> {
    let mut incoming = incoming.iter();
    let mut outgoing = outgoing.iter();
    let mut pending = None;
    std::iter::from_fn(move || {
        if let Some(record) = pending.take() {
            return Some((TraversalDirection::Out, record));
        }
        if let Some(record) = incoming.next() {
            pending = outgoing.next();
            return Some((TraversalDirection::In, record));
        }
        outgoing
            .next()
            .map(|record| (TraversalDirection::Out, record))
    })
}

fn local_endpoint(direction: TraversalDirection, record: &rift_analysis::Edge) -> EdgeEndpoint<'_> {
    let symbol = match direction {
        TraversalDirection::In => record.from(),
        TraversalDirection::Out => record.to(),
    };
    (direction, record.kind().into(), symbol.as_str())
}

fn project_edges(reads: &ReadService, id: &SymbolFqdn) -> Vec<SymbolEdge> {
    let store = reads.edges();
    if !store.is_complete() {
        section_warning("edges", "the captured index omits some edges");
    }
    let edges = adjacent_records(store.incoming(id), store.outgoing(id))
        .map(|(direction, record)| local_endpoint(direction, record));
    bounded_edges(edges)
}

struct EdgeBudget {
    records: u64,
    bytes: u64,
}

impl Default for EdgeBudget {
    fn default() -> Self {
        Self {
            records: SYMBOL_EDGES_MAX,
            bytes: FACETS_SOURCE_BYTES_MAX,
        }
    }
}

impl EdgeBudget {
    fn admit<'a>(
        &mut self,
        edges: &mut BTreeSet<EdgeEndpoint<'a>>,
        edge: EdgeEndpoint<'a>,
    ) -> bool {
        if edges.contains(&edge) {
            return true;
        }
        let (_, kind, symbol) = edge;
        let bytes = kind
            .len()
            .checked_add(symbol.len())
            .and_then(|bytes| u64::try_from(bytes).ok());
        let Some(remaining_bytes) = bytes.and_then(|bytes| self.bytes.checked_sub(bytes)) else {
            return false;
        };
        let Some(remaining_records) = self.records.checked_sub(1) else {
            return false;
        };
        self.records = remaining_records;
        self.bytes = remaining_bytes;
        edges.insert(edge);
        true
    }
}

fn bounded_edges<'a>(edges: impl Iterator<Item = EdgeEndpoint<'a>>) -> Vec<SymbolEdge> {
    let mut unique = BTreeSet::new();
    let mut budget = EdgeBudget::default();
    for edge in edges {
        if !budget.admit(&mut unique, edge) {
            section_warning("edges", "the selected edge bound omits some edges");
            break;
        }
    }
    edge_endpoints(unique)
}

fn edge_endpoints(edges: BTreeSet<EdgeEndpoint<'_>>) -> Vec<SymbolEdge> {
    edges
        .into_iter()
        .map(|(direction, kind, symbol)| SymbolEdge {
            direction,
            kind: ExactKind(kind.to_owned()),
            symbol: SymbolFqdn::parse(symbol).expect("canonical symbol FQDN"),
        })
        .collect()
}

pub(in crate::server) fn project_facets(
    reads: &ReadService,
    params: &FacetsParams,
) -> Result<SymbolFacets, RiftError> {
    let mut answer = SymbolFacets::from(reads.facets(params)?);
    if answer.declarations.is_empty() {
        return Ok(answer);
    }
    let key = answer.fqdn.clone();
    let store = reads.edges();
    if !store.is_complete() {
        section_warning("edges", "the captured index omits some edges");
    }
    let records =
        adjacent_records(store.incoming(&key), store.outgoing(&key)).map(|(direction, record)| {
            let occurrence = record.occurrence();
            let range = occurrence.range();
            (
                local_endpoint(direction, record),
                occurrence.unit(),
                TextRange {
                    start: range.start(),
                    end: range.end(),
                },
            )
        });
    attach_facet_edges(&mut answer, records, |unit| {
        unit.as_str().parse::<rift_core::SourceUnitId>().ok()
    });
    Ok(answer)
}

fn attach_facet_edges<'a, Unit: Ord + 'a>(
    facets: &mut SymbolFacets,
    records: impl Iterator<Item = (EdgeEndpoint<'a>, &'a Unit, TextRange)>,
    source_unit: impl Fn(&SourceUnitId) -> Option<Unit>,
) {
    let scopes = FacetScopes::new(
        facets
            .declarations
            .iter()
            .map(|declaration| &declaration.facet.span)
            .map(|span| Some((source_unit(&span.unit)?, span.range.clone()))),
    );
    let mut selected = vec![BTreeSet::new(); facets.declarations.len()];
    let mut budget = EdgeBudget::default();
    'records: for (edge, unit, occurrence) in records {
        for position in scopes.holding(unit, &occurrence) {
            if !budget.admit(&mut selected[position], edge) {
                section_warning("edges", "the selected facet edge bound omits some edges");
                break 'records;
            }
        }
    }
    for (facet, edges) in facets.declarations.iter_mut().zip(selected) {
        facet.edges = edge_endpoints(edges);
    }
}

/// The byte ranges of a symbol's declarations, by source unit.
struct FacetScopes<Unit> {
    scopes: BTreeMap<Unit, Vec<(usize, TextRange)>>,
}

impl<Unit: Ord> FacetScopes<Unit> {
    /// The scopes of declarations in answer order; `None` places a declaration nowhere.
    fn new(spans: impl Iterator<Item = Option<(Unit, TextRange)>>) -> Self {
        let mut scopes: BTreeMap<Unit, Vec<_>> = BTreeMap::new();
        for (position, span) in spans.enumerate() {
            if let Some((unit, range)) = span {
                scopes.entry(unit).or_default().push((position, range));
            }
        }
        Self { scopes }
    }

    /// The positions of the declarations whose range holds `occurrence` in `unit`.
    fn holding<'s>(
        &'s self,
        unit: &Unit,
        occurrence: &'s TextRange,
    ) -> impl Iterator<Item = usize> + 's {
        self.scopes
            .get(unit)
            .into_iter()
            .flatten()
            .filter(|(_, span)| occurrence.start >= span.start && occurrence.end <= span.end)
            .map(|(position, _)| *position)
    }
}

/// Where a symbol is declared: its path or released unit, and its first line.
type Place = (Option<ProjectPath>, Option<SourceUnitId>, u64);

/// The edges the declarations of one symbol list: every incoming edge of the symbol, since a
/// reference names the symbol and not one declaration, and for each declaration the outgoing
/// edges that occur in it.
struct SymbolFacetEdges<'a> {
    incoming: BTreeSet<EdgeEndpoint<'a>>,
    outgoing: Vec<BTreeSet<EdgeEndpoint<'a>>>,
}

impl<'a> SymbolFacetEdges<'a> {
    /// Selects the edges of `count` declarations in `scopes`; each direction spends its own
    /// edge budget.
    fn select<Unit: Ord + 'a>(
        scopes: &FacetScopes<Unit>,
        count: usize,
        incoming: impl Iterator<Item = EdgeEndpoint<'a>>,
        outgoing: impl Iterator<Item = (EdgeEndpoint<'a>, &'a Unit, TextRange)>,
    ) -> Self {
        let mut arriving = BTreeSet::new();
        let mut budget = EdgeBudget::default();
        for edge in incoming {
            if !budget.admit(&mut arriving, edge) {
                section_warning("edges", "the selected facet edge bound omits some edges");
                break;
            }
        }
        let mut leaving = vec![BTreeSet::new(); count];
        let mut budget = EdgeBudget::default();
        'records: for (edge, unit, occurrence) in outgoing {
            for position in scopes.holding(unit, &occurrence) {
                if !budget.admit(&mut leaving[position], edge) {
                    section_warning("edges", "the selected facet edge bound omits some edges");
                    break 'records;
                }
            }
        }
        Self {
            incoming: arriving,
            outgoing: leaving,
        }
    }

    /// The symbols [`Self::attach`] lists.
    fn shown_symbols(&self) -> impl Iterator<Item = &'a str> + '_ {
        std::iter::once(&self.incoming)
            .chain(&self.outgoing)
            .flat_map(|edges| edges.iter().take(shown_max()).map(|edge| edge.2))
    }

    /// Lists the edges of each declaration, every listed symbol placed by `locate`.
    fn attach(
        &self,
        declarations: &mut [SymbolFacet],
        locate: &mut impl FnMut(&SymbolFqdn) -> Option<Place>,
    ) {
        let arriving = direction_edges(TraversalDirection::In, &self.incoming, locate);
        for (declaration, leaving) in declarations.iter_mut().zip(&self.outgoing) {
            declaration.edges = arriving
                .iter()
                .cloned()
                .chain(direction_edges(TraversalDirection::Out, leaving, locate))
                .collect();
        }
    }
}

/// [`FACET_EDGES_SHOWN_MAX`] as a count of listed edges.
fn shown_max() -> usize {
    usize::try_from(FACET_EDGES_SHOWN_MAX).unwrap_or(usize::MAX)
}

/// The first [`FACET_EDGES_SHOWN_MAX`] of `edges`, all in `direction`, with their total, every
/// listed symbol placed by `locate`. `None` when there are none.
fn direction_edges(
    direction: TraversalDirection,
    edges: &BTreeSet<EdgeEndpoint<'_>>,
    locate: &mut impl FnMut(&SymbolFqdn) -> Option<Place>,
) -> Option<FacetEdges> {
    if edges.is_empty() {
        return None;
    }
    let listed: Vec<FacetEdge> = edges
        .iter()
        .take(shown_max())
        .map(|&(_, kind, symbol)| {
            let fqdn = SymbolFqdn::parse(symbol).expect("canonical symbol FQDN");
            let (path, unit, line) = match locate(&fqdn) {
                Some((path, unit, line)) => (path, unit, Some(line)),
                None => (None, None, None),
            };
            FacetEdge {
                kind: ExactKind(kind.to_owned()),
                fqdn,
                path,
                unit,
                line,
            }
        })
        .collect();
    Some(FacetEdges {
        direction,
        total: u64::try_from(edges.len()).unwrap_or(u64::MAX),
        shown: u64::try_from(listed.len()).unwrap_or(FACET_EDGES_SHOWN_MAX),
        edges: listed,
    })
}

/// Attaches to each declaration of the project symbol `params` reads its first incoming and
/// outgoing edges with their totals, from the edges the `edges` tool reads. Each listed
/// symbol of the same project is placed at its first declaration.
fn project_facet_edges(
    reads: &ReadService,
    params: &ExactSymbolParams,
    declarations: &mut [SymbolFacet],
) {
    if declarations.is_empty() {
        return;
    }
    let id = &params.fqdn;
    let store = reads.edges();
    if !store.is_complete() {
        section_warning("edges", "the captured index omits some edges");
    }
    let scopes = FacetScopes::new(declarations.iter().map(|declaration| {
        let span = declaration.binding.span()?;
        Some((
            span.unit.0.parse::<rift_core::SourceUnitId>().ok()?,
            span.range,
        ))
    }));
    let incoming = store
        .incoming(id)
        .iter()
        .map(|record| local_endpoint(TraversalDirection::In, record));
    let outgoing = store.outgoing(id).iter().map(|record| {
        let occurrence = record.occurrence();
        let range = occurrence.range();
        (
            local_endpoint(TraversalDirection::Out, record),
            occurrence.unit(),
            TextRange {
                start: range.start(),
                end: range.end(),
            },
        )
    });
    let selected = SymbolFacetEdges::select(&scopes, declarations.len(), incoming, outgoing);
    let owner = id.namespace();
    let mut places: BTreeMap<SymbolFqdn, Option<Place>> = BTreeMap::new();
    let mut locate = |fqdn: &SymbolFqdn| {
        places
            .entry(fqdn.clone())
            .or_insert_with(|| {
                if fqdn.namespace() != owner {
                    return None;
                }
                let exact = ExactSymbolParams {
                    fqdn: fqdn.clone(),
                    registry: None,
                    include: SymbolInclude::default(),
                    revision: params.revision.clone(),
                    page: 1,
                    max_results: 1,
                };
                match reads.exact_symbol(&exact, true) {
                    Ok(ExactSymbolResult::Found { declarations, .. }) => {
                        declarations.into_iter().next().map(first_place)
                    }
                    Ok(_) | Err(_) => None,
                }
            })
            .clone()
    };
    selected.attach(declarations, &mut locate);
}

/// The place of one declaration.
fn first_place(declaration: rift_protocol::symbol_read::SymbolFacet) -> Place {
    (declaration.path, declaration.unit, declaration.line)
}

pub(super) async fn release_sections(
    client: &GlobalClient,
    deadline: RequestDeadline,
    sections: &SymbolSections,
    id: &SymbolFqdn,
    found: &mut FoundSymbol,
) {
    let revision = &found.revision;
    let registry = found.symbol.registry.as_ref();
    let offset = found.pagination.offset();
    let declarations = &mut found.declarations;
    let sources = async {
        if sections.contains(&SymbolSection::Source) && !declarations.is_empty() {
            attach_release_sources(
                client,
                deadline,
                id,
                revision,
                registry,
                offset,
                declarations,
            )
            .await;
        }
    };
    let history = async {
        if sections.contains(&SymbolSection::History) {
            release_history(client, deadline, id, revision, registry).await
        } else {
            None
        }
    };
    let ((), history) = tokio::join!(sources, history);
    found.history = history;
}

/// The edges of each package or runtime symbol of `ids` at one collected `revision`, in
/// request order, read from the global API with one request per direction for the whole
/// list. `None` when neither direction's read answered.
pub(super) async fn release_symbol_edges(
    client: &GlobalClient,
    deadline: RequestDeadline,
    ids: &SymbolFqdns,
    revision: &Revision,
    registry: Option<&Registry>,
) -> Option<Vec<Vec<SymbolEdge>>> {
    release_edge_inventories(client, deadline, ids, revision, registry)
        .await
        .map(|inventories| {
            inventories
                .iter()
                .map(|inventory| bounded_edges(released_edges(inventory).map(|(edge, _)| edge)))
                .collect()
        })
}

async fn attach_release_sources(
    client: &GlobalClient,
    deadline: RequestDeadline,
    id: &SymbolFqdn,
    revision: &Revision,
    registry: Option<&Registry>,
    offset: usize,
    declarations: &mut [SymbolFacet],
) {
    let result = release_sources(
        client,
        deadline,
        id,
        revision,
        registry,
        offset,
        declarations,
    )
    .await;
    if let Err(error) = result {
        section_warning("source", &format!("{error:?}"));
    } else if declarations
        .iter()
        .any(|declaration| declaration.source.is_none())
    {
        section_warning(
            "source",
            "some released declaration source was unavailable within the source bounds",
        );
    }
}

async fn release_sources(
    client: &GlobalClient,
    deadline: RequestDeadline,
    id: &SymbolFqdn,
    revision: &Revision,
    registry: Option<&Registry>,
    offset: usize,
    declarations: &mut [SymbolFacet],
) -> Result<(), ToolFailure> {
    let capabilities = within_deadline(deadline, "symbols", client.capabilities()).await?;
    let per_page = usize::try_from(capabilities.bounds.page_limit_max)
        .unwrap_or(FACETS_DECLARATIONS_MAX)
        .clamp(1, FACETS_DECLARATIONS_MAX);
    let first = offset / per_page + 1;
    let last = offset.saturating_add(declarations.len().saturating_sub(1)) / per_page + 1;
    let positions: BTreeMap<_, _> = declarations
        .iter()
        .enumerate()
        .filter_map(|(position, declaration)| Some((declaration.binding.span()?, position)))
        .collect();
    let mut remaining = FACETS_SOURCE_BYTES_MAX;
    let mut request = FacetsParams {
        registry: registry.cloned(),
        fqdn: rift_protocol::symbol_read::SymbolFqdns::one(id.clone()),
        revision: Some(revision.clone()),
        page: first as u64,
        max_results: per_page as u64,
    };
    for page in (first..=last).take(SOURCE_PAGES_MAX) {
        if remaining == 0 {
            break;
        }
        request.page = page as u64;
        let answer = within_deadline(deadline, "symbols", client.symbol_facets(&request)).await?;
        crate::output::log_warnings(&answer.warnings);
        for facet in answer.declarations {
            let Some(&position) = positions.get(&facet.span) else {
                continue;
            };
            let declaration = &mut declarations[position];
            declaration.source =
                release_excerpt(&declaration.binding, facet.source, &mut remaining);
        }
    }
    Ok(())
}

fn release_excerpt(
    binding: &rift_protocol::symbol_read::SymbolFacet,
    source: SourceExcerpt,
    remaining: &mut u64,
) -> Option<SourceExcerpt> {
    if binding.unit.as_ref()? != &source.span.unit || binding.range.end > source.span.range.end {
        return None;
    }
    let start = usize::try_from(binding.range.start.checked_sub(source.span.range.start)?).ok()?;
    let end = usize::try_from(binding.range.end.checked_sub(source.span.range.start)?).ok()?;
    let text = source.text.get(start..end)?;
    excerpt(source.span.unit, &binding.range, text, remaining)
}

async fn release_history(
    client: &GlobalClient,
    deadline: RequestDeadline,
    id: &SymbolFqdn,
    revision: &Revision,
    registry: Option<&Registry>,
) -> Option<SymbolHistory> {
    let request = ExactSymbolParams {
        registry: registry.cloned(),
        fqdn: id.clone(),
        revision: Some(revision.clone()),
        page: 1,
        max_results: 1,
        include: SymbolInclude {
            history: true,
            documentation: false,
        },
    };
    match within_deadline(deadline, "symbols", client.symbol(&request)).await {
        Ok(ExactSymbolResult::Found {
            history, warnings, ..
        }) => {
            crate::output::log_warnings(&warnings);
            history
        }
        Ok(_) => {
            section_warning(
                "history",
                "the selected release did not supply symbol history",
            );
            None
        }
        Err(error) => {
            section_warning("history", &format!("{error:?}"));
            None
        }
    }
}

struct ReleaseAdjacency {
    incoming: Vec<EdgeRecord>,
    outgoing: Vec<EdgeRecord>,
}

/// The adjacency of each symbol of `ids`, in request order: one outgoing and one incoming
/// edge request for the whole list.
async fn release_edge_inventories(
    client: &GlobalClient,
    deadline: RequestDeadline,
    ids: &SymbolFqdns,
    revision: &Revision,
    registry: Option<&Registry>,
) -> Option<Vec<ReleaseAdjacency>> {
    let outgoing = Box::pin(release_edges(
        client,
        deadline,
        ids,
        revision,
        registry,
        TraversalDirection::Out,
        None,
    ))
    .await;
    let view = outgoing.as_ref().map(|page| page.view.id.clone());
    let incoming = Box::pin(release_edges(
        client,
        deadline,
        ids,
        revision,
        registry,
        TraversalDirection::In,
        view,
    ))
    .await;
    join_release_pages(ids.as_slice().len(), outgoing, incoming)
}

/// The adjacency of each of `count` requested symbols from one page per direction, whose
/// groups answer the symbols in request order.
fn join_release_pages(
    count: usize,
    outgoing: Option<EdgeSearchPage>,
    mut incoming: Option<EdgeSearchPage>,
) -> Option<Vec<ReleaseAdjacency>> {
    fn records(page: Option<EdgeSearchPage>, count: usize) -> Vec<Vec<EdgeRecord>> {
        let mut records = vec![Vec::new(); count];
        for (slot, group) in records
            .iter_mut()
            .zip(page.into_iter().flat_map(|page| page.groups))
        {
            *slot = group.edges;
        }
        records
    }
    if let (Some(first), Some(second)) = (&outgoing, &incoming)
        && (first.view != second.view
            || first.analyzer_revision != second.analyzer_revision
            || first.corpus_revision != second.corpus_revision)
    {
        section_warning(
            "edges",
            "the incoming edge page does not belong to the selected release view",
        );
        incoming = None;
    }
    if incoming.is_none() && outgoing.is_none() {
        return None;
    }
    let incoming = records(incoming, count);
    let outgoing = records(outgoing, count);
    Some(
        incoming
            .into_iter()
            .zip(outgoing)
            .map(|(incoming, outgoing)| ReleaseAdjacency { incoming, outgoing })
            .collect(),
    )
}

fn released_edges(
    inventory: &ReleaseAdjacency,
) -> impl Iterator<Item = (EdgeEndpoint<'_>, Option<&SourceUnitSpan>)> {
    adjacent_records(&inventory.incoming, &inventory.outgoing).map(|(direction, record)| {
        (
            released_endpoint(direction, record),
            record.edge.occurrence.as_ref(),
        )
    })
}

/// Attaches to each declaration of each found package or runtime symbol its first incoming
/// and outgoing edges with their totals: one edge read per direction for the symbols of each
/// release, then one exact read places the listed symbols of that release.
pub(super) async fn attach_release_symbol_edges<'a>(
    client: &GlobalClient,
    deadline: RequestDeadline,
    found: impl Iterator<Item = &'a mut FoundSymbol>,
) {
    let mut releases: Vec<(Revision, Option<Registry>, Vec<&mut FoundSymbol>)> = Vec::new();
    for symbol in found {
        // An unnamed symbol has no edge read; skipping it keeps members and inventories aligned.
        if symbol.declarations.is_empty() || symbol.symbol.fqdn.is_none() {
            continue;
        }
        let registry = symbol.symbol.registry.clone();
        match releases
            .iter_mut()
            .find(|(revision, owner, _)| *revision == symbol.revision && *owner == registry)
        {
            Some((_, _, members)) => members.push(symbol),
            None => releases.push((symbol.revision.clone(), registry, vec![symbol])),
        }
    }
    for (revision, registry, members) in releases {
        let fqdns = members
            .iter()
            .filter_map(|symbol| symbol.symbol.fqdn.clone())
            .collect();
        let Ok(ids) = SymbolFqdns::new(fqdns) else {
            section_warning("edges", "the answer names one symbol twice");
            continue;
        };
        let Some(inventories) =
            release_edge_inventories(client, deadline, &ids, &revision, registry.as_ref()).await
        else {
            continue;
        };
        let selections: Vec<_> = members
            .iter()
            .zip(&inventories)
            .map(|(symbol, inventory)| {
                let scopes = FacetScopes::new(
                    symbol
                        .declarations
                        .iter()
                        .map(|declaration| declaration.binding.span())
                        .map(|span| span.map(|span| (span.unit, span.range))),
                );
                let incoming = inventory
                    .incoming
                    .iter()
                    .map(|record| released_endpoint(TraversalDirection::In, record));
                let outgoing = inventory.outgoing.iter().filter_map(|record| {
                    let occurrence = record.edge.occurrence.as_ref()?;
                    Some((
                        released_endpoint(TraversalDirection::Out, record),
                        &occurrence.unit,
                        occurrence.range.clone(),
                    ))
                });
                SymbolFacetEdges::select(&scopes, symbol.declarations.len(), incoming, outgoing)
            })
            .collect();
        let owner = revision.point();
        let listed: BTreeSet<SymbolFqdn> = selections
            .iter()
            .flat_map(SymbolFacetEdges::shown_symbols)
            .filter_map(|symbol| SymbolFqdn::parse(symbol).ok())
            .filter(|fqdn| matches!(owner, RevisionPoint::Release(namespace, _) if fqdn.namespace() == *namespace))
            .collect();
        let places = release_places(client, deadline, listed, &revision, registry.as_ref()).await;
        let mut locate = |fqdn: &SymbolFqdn| places.get(fqdn).cloned();
        for (symbol, selected) in members.into_iter().zip(&selections) {
            selected.attach(&mut symbol.declarations, &mut locate);
        }
    }
}

/// The first declaration of each of `fqdns` at one release, read in requests of at most
/// [`SYMBOL_FQDNS_MAX`] symbols; a symbol whose read fails has no place.
async fn release_places(
    client: &GlobalClient,
    deadline: RequestDeadline,
    fqdns: BTreeSet<SymbolFqdn>,
    revision: &Revision,
    registry: Option<&Registry>,
) -> BTreeMap<SymbolFqdn, Place> {
    let mut places = BTreeMap::new();
    let fqdns: Vec<_> = fqdns.into_iter().collect();
    for chunk in fqdns.chunks(SYMBOL_FQDNS_MAX) {
        let Ok(ids) = SymbolFqdns::new(chunk.to_vec()) else {
            continue;
        };
        let request = ExactSymbolsParams {
            fqdn: ids,
            registry: registry.cloned(),
            include: SymbolInclude::default(),
            revision: Some(revision.clone()),
            page: 1,
            max_results: 1,
        };
        match within_deadline(deadline, "symbols", client.symbols(&request)).await {
            Ok(answer) => {
                for (fqdn, exact) in chunk.iter().zip(answer.symbols) {
                    if let ExactSymbolResult::Found { declarations, .. } = exact
                        && let Some(declaration) = declarations.into_iter().next()
                    {
                        places.insert(fqdn.clone(), first_place(declaration));
                    }
                }
            }
            Err(error) => section_warning("edges", &format!("{error:?}")),
        }
    }
    places
}

fn released_endpoint(direction: TraversalDirection, record: &EdgeRecord) -> EdgeEndpoint<'_> {
    let edge = &record.edge;
    let symbol = match direction {
        TraversalDirection::In => &edge.from,
        TraversalDirection::Out => &edge.to,
    };
    (direction, edge.kind.0.as_str(), symbol.as_str())
}

/// Attaches to each declaration of `facets` the release edges with an occurrence in it: one
/// edge read per direction for the symbols of each release.
pub(super) async fn attach_release_facet_edges<'a>(
    client: &GlobalClient,
    deadline: RequestDeadline,
    facets: impl Iterator<Item = &'a mut SymbolFacets>,
) {
    let mut releases: Vec<(Revision, Option<ReleaseOrigin>, Vec<&mut SymbolFacets>)> = Vec::new();
    for symbol in facets {
        if symbol.declarations.is_empty() {
            continue;
        }
        match releases
            .iter_mut()
            .find(|(revision, origin, _)| *revision == symbol.revision && *origin == symbol.origin)
        {
            Some((_, _, members)) => members.push(symbol),
            None => releases.push((symbol.revision.clone(), symbol.origin.clone(), vec![symbol])),
        }
    }
    for (revision, origin, members) in releases {
        let Ok(ids) = SymbolFqdns::new(members.iter().map(|symbol| symbol.fqdn.clone()).collect())
        else {
            section_warning("edges", "the answer names one symbol twice");
            continue;
        };
        let registry = origin.as_ref().and_then(ReleaseOrigin::registry);
        let Some(inventories) =
            release_edge_inventories(client, deadline, &ids, &revision, registry).await
        else {
            continue;
        };
        for (symbol, inventory) in members.into_iter().zip(&inventories) {
            let records = released_edges(inventory).filter_map(|(edge, occurrence)| {
                occurrence.map(|occurrence| (edge, &occurrence.unit, occurrence.range.clone()))
            });
            attach_facet_edges(symbol, records, |unit| Some(unit.clone()));
        }
    }
}

async fn release_edges(
    client: &GlobalClient,
    deadline: RequestDeadline,
    ids: &SymbolFqdns,
    revision: &Revision,
    registry: Option<&Registry>,
    direction: TraversalDirection,
    view: Option<CapturedViewId>,
) -> Option<EdgeSearchPage> {
    let RevisionPoint::Release(owner, version) = revision.point() else {
        return None;
    };
    let (packages, runtimes) = match owner {
        SymbolNamespace::Package { manager, name, .. } => (
            vec![PackageIdentity {
                manager: manager.clone(),
                registry: registry?.as_str().to_owned(),
                name: name.clone(),
                version: version.to_owned(),
            }],
            Vec::new(),
        ),
        SymbolNamespace::Runtime { runtime } => (
            Vec::new(),
            vec![RuntimeIdentity {
                runtime: runtime.clone(),
                version: version.to_owned(),
            }],
        ),
        _ => return None,
    };
    let request = EdgeSearchRequest {
        edges: EdgeSelection {
            fqdn: ids.clone(),
            direction,
            kinds: Vec::new(),
        },
        packages,
        runtimes,
        include: EdgeInclude::default(),
        view,
    };
    let count = u64::try_from(ids.as_slice().len()).unwrap_or(u64::MAX);
    let limits = EdgeReadLimits {
        requests_max: 1,
        records_max: SYMBOL_EDGES_MAX.saturating_mul(count),
        bytes_max: FACETS_SOURCE_BYTES_MAX,
    };
    match within_deadline(deadline, "edges", client.edge_pages(&request, limits)).await {
        Ok(EdgeSearchResult::Page(page)) => {
            crate::output::log_warnings(&page.warnings);
            Some(page)
        }
        Ok(EdgeSearchResult::Unavailable(reason)) => {
            section_warning("edges", &format!("{reason:?}"));
            None
        }
        Err(error) => {
            section_warning("edges", &format!("{error:?}"));
            None
        }
    }
}

fn section_warning(section: &'static str, detail: &str) {
    rift_tracing::warn!(
        component = "mcp",
        operation = "read.symbol.section",
        section,
        detail,
        "symbol section is unavailable"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::symbol_read::SYMBOL_MAX_RESULTS;
    use serde_json::json;

    const SYMBOL: &str = "rift://symbol/local/~/rust/app/known";
    const NEIGHBOR: &str = "rift://symbol/local/~/rust/app/helper";

    /// An edge store the edge bound cut short still answers what it holds, and each section
    /// that reads it records that the captured index omits some edges.
    #[tokio::test]
    async fn an_incomplete_edge_store_warns_beside_the_edges_it_holds()
    -> Result<(), Box<dyn std::error::Error>> {
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("Cargo.toml"),
            "[package]\nname='beacon'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
        )?;
        std::fs::write(
            directory.path().join("lib.rs"),
            "pub fn helper() {}\npub fn first() { helper(); }\npub fn second() { helper(); }\n",
        )?;
        let reads = ReadService::build(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default().with_edges(1)?,
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            rift_protocol::configuration::HistoryConfiguration::default(),
        )?;
        let store = reads.edges();
        assert!(!store.is_complete());
        let lookup = serde_json::from_value(json!({"name": "helper", "scope": "local"}))?;
        let answer = reads.lookup_symbol(&lookup)?;
        let target = answer
            .hits
            .iter()
            .find(|hit| hit.symbol.name == "helper")
            .and_then(|hit| hit.symbol.fqdn.clone())
            .ok_or("an identified helper")?;
        let key = rift_protocol::identity::SymbolFqdn::parse(target.as_str())?;

        let edges = project_edges(&reads, &target);
        assert_eq!(
            edges.len(),
            store.incoming(&key).len() + store.outgoing(&key).len()
        );
        let params: FacetsParams = serde_json::from_value(json!({"fqdn": target.as_str()}))?;
        let facets = project_facets(&reads, &params)?;
        assert!(!facets.declarations.is_empty());
        drop(recorder);

        let warned = drain
            .queued_records()
            .into_iter()
            .filter(|record| {
                record.message() == "symbol section is unavailable"
                    && record.fields().contains("\"section\":\"edges\"")
            })
            .count();
        assert_eq!(warned, 2);
        Ok(())
    }

    #[test]
    fn a_declaration_without_edges_lists_no_direction() {
        let mut locate = |_: &SymbolFqdn| -> Option<Place> { None };
        let empty = BTreeSet::new();
        assert!(direction_edges(TraversalDirection::In, &empty, &mut locate).is_none());
        let scopes = FacetScopes::<String>::new(std::iter::once(None));
        let selected = SymbolFacetEdges::select(&scopes, 1, std::iter::empty(), std::iter::empty());
        assert!(selected.incoming.is_empty());
        assert_eq!(selected.outgoing, vec![BTreeSet::new()]);
        let edges = BTreeSet::from([(TraversalDirection::Out, "calls", NEIGHBOR)]);
        let only =
            direction_edges(TraversalDirection::Out, &edges, &mut locate).expect("one direction");
        assert_eq!(
            (only.direction, only.total, only.shown, only.edges[0].line),
            (TraversalDirection::Out, 1, 1, None)
        );
    }

    #[test]
    fn each_direction_spends_its_own_edge_budget() {
        let callers: Vec<String> = (0..=SYMBOL_EDGES_MAX)
            .map(|index| format!("{NEIGHBOR}{index}"))
            .collect();
        let unit = "unit".to_owned();
        let scopes = FacetScopes::new(std::iter::once(Some((
            unit.clone(),
            TextRange { start: 0, end: 10 },
        ))));
        let selected = SymbolFacetEdges::select(
            &scopes,
            1,
            callers
                .iter()
                .map(|caller| (TraversalDirection::In, "calls", caller.as_str())),
            std::iter::once((
                (TraversalDirection::Out, "calls", NEIGHBOR),
                &unit,
                TextRange { start: 1, end: 2 },
            )),
        );
        assert!(
            selected.incoming.len() < callers.len(),
            "the bound stops `in`"
        );
        assert_eq!(selected.outgoing[0].len(), 1);
    }

    #[test]
    fn default_symbol_budget_admits_both_directions_before_stopping() {
        let incoming = vec![NEIGHBOR; usize::try_from(SYMBOL_MAX_RESULTS).expect("bounded") + 1];
        let outgoing = [NEIGHBOR];
        let mut budget = EdgeBudget {
            records: 2,
            bytes: FACETS_SOURCE_BYTES_MAX,
        };
        let mut reached = BTreeSet::new();
        let mut records = adjacent_records(&incoming, &outgoing);
        for (direction, symbol) in records.by_ref().take(2) {
            assert!(budget.admit(&mut reached, (direction, "calls", symbol)));
        }
        assert_eq!(
            reached,
            BTreeSet::from([
                (TraversalDirection::In, "calls", NEIGHBOR),
                (TraversalDirection::Out, "calls", NEIGHBOR),
            ])
        );
        assert_eq!(budget.records, 0);
    }

    #[test]
    fn occurrences_outside_a_facet_do_not_spend_its_budget() -> Result<(), serde_json::Error> {
        let unit = SourceUnitId::project("lib.rs");
        let mut facets: SymbolFacets = serde_json::from_value(json!({
            "fqdn": SYMBOL,
            "declarations": [{
                "span":{"unit":unit,"range":{"start":0,"end":2}}, "kind":"function_item",
                "source":{"span":{"unit":unit,"range":{"start":0,"end":2}},"text":"fn"},
                "syntax":[]
            }],
            "pagination":{"page":1,"pages":1,"max_results":10,"total":1},
            "revision":"rift://revision/tree/aaaaaaaaaaaaaaaa.1"
        }))?;
        let outside = (
            (TraversalDirection::In, "calls", SYMBOL),
            &unit,
            TextRange { start: 4, end: 6 },
        );
        let inside = (
            (TraversalDirection::Out, "calls", NEIGHBOR),
            &unit,
            TextRange { start: 1, end: 2 },
        );
        let limit = usize::try_from(SYMBOL_MAX_RESULTS).expect("bounded");
        let records = std::iter::repeat_n(outside, limit + 1).chain([inside]);
        attach_facet_edges(&mut facets, records, |unit| Some(unit.clone()));
        let [edge] = facets.declarations[0].edges.as_slice() else {
            panic!(
                "one occurrence belongs to the facet: {:?}",
                facets.declarations[0].edges
            );
        };
        assert_eq!(edge.direction, TraversalDirection::Out);
        assert_eq!(edge.symbol.as_str(), NEIGHBOR);
        Ok(())
    }

    #[test]
    fn a_release_page_from_another_corpus_does_not_join_the_answer() -> Result<(), serde_json::Error>
    {
        let outgoing: EdgeSearchPage = serde_json::from_value(json!({
            "groups":[{"seed":SYMBOL,"complete":true,"edges":[
                {"id":"a".repeat(64),"edge":{"from":SYMBOL,"to":NEIGHBOR,
                    "kind":"calls","kinds":["calls"],"derivation":"resolution"}}
            ]}],
            "analyzer_revision":"analyzer-v1",
            "corpus_revision":"corpus-v1",
            "view":{"id":"a".repeat(64),"expires_at":"2099-10-10T10:05:00Z"}
        }))?;
        let mut mismatched = outgoing.clone();
        mismatched.corpus_revision = "corpus-v2".to_owned();
        let accepted = join_release_pages(1, Some(outgoing.clone()), Some(mismatched))
            .expect("the first accepted page remains");
        assert_eq!(accepted[0].outgoing.len(), 1);
        assert!(accepted[0].incoming.is_empty());
        let matched = join_release_pages(1, Some(outgoing.clone()), Some(outgoing))
            .expect("both matching pages remain");
        assert_eq!(matched[0].outgoing.len(), 1);
        assert_eq!(matched[0].incoming.len(), 1);
        Ok(())
    }
}
