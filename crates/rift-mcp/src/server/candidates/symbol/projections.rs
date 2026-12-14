//! Optional sections of an exact symbol read, and the edges of one symbol.

use std::collections::{BTreeMap, BTreeSet};

use rift_cloud_client::{GlobalClient, edges::EdgeReadLimits};
use rift_error::RiftError;
use rift_protocol::edge_read::{
    EdgeInclude, EdgeRecord, EdgeSearchPage, EdgeSearchRequest, EdgeSearchResult, EdgeSelection,
};
use rift_protocol::identity::{Registry, ReleaseOrigin, SymbolNamespace};
use rift_protocol::mcp_edges::{SYMBOL_EDGES_MAX, SymbolEdge, SymbolEdges};
use rift_protocol::mcp_symbol::{
    CONTRIBUTION_EDGES_SHOWN_MAX, ContributionEdge, ContributionEdges, FoundSymbol,
    SymbolContribution, SymbolResult, SymbolSection, SymbolSections,
};
use rift_protocol::read::{
    ExactKind, PackageIdentity, ProjectPath, RuntimeIdentity, SOURCE_READ_BYTES_MAX, SourceAddress,
    SourceExcerpt, SourceUnitSpan, SymbolAddress, SymbolHistory, SymbolInclude, TextRange,
    TraversalDirection,
};
use rift_protocol::revision::{Revision, RevisionPoint};
use rift_protocol::symbol_read::{
    CapturedViewId, ExactSymbolParams, ExactSymbolResult, ExactSymbolsParams, SYMBOL_FQDNS_MAX,
    SymbolFqdns,
};
use rift_server::ReadService;

use super::{super::ToolFailure, within_deadline};
use crate::server::RequestDeadline;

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
            project_sources(reads, &found.revision, &mut found.declarations)?;
        }
        project_contribution_edges(reads, params, &mut found.declarations);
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
    id: &SymbolAddress,
    revision: Option<&Revision>,
) -> Result<SymbolEdges, RiftError> {
    let exact = ExactSymbolParams {
        context: rift_protocol::identity::SymbolNamespace::Local,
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

/// Attaches each declaration's source at the publication's revision. The answer carries
/// every declaration's source or the read fails.
fn project_sources(
    reads: &ReadService,
    revision: &Revision,
    declarations: &mut [SymbolContribution],
) -> Result<(), RiftError> {
    let mut remaining = SOURCE_READ_BYTES_MAX;
    for declaration in declarations {
        let binding = &declaration.binding;
        let Some(span) = binding.span() else {
            continue;
        };
        let text = reads
            .declaration_source(binding)
            .ok_or_else(|| sources_unavailable("the publication holds no declaration source"))?;
        let uri = rift_protocol::source_bytes::selected_source_address(&span, revision, None)?;
        declaration.source = Some(excerpt(&uri, text, &mut remaining)?);
    }
    Ok(())
}

fn sources_unavailable(detail: &'static str) -> RiftError {
    rift_error::errors::server::read_unavailable()
        .operation("sources")
        .detail(detail)
        .error()
}

/// The source text at `uri`, the address of the selected state that holds it, charged to
/// the answer's source byte bound.
fn excerpt(
    uri: &SourceAddress,
    text: &str,
    remaining: &mut u64,
) -> Result<SourceExcerpt, RiftError> {
    let exceeded = || sources_unavailable("declaration sources exceed the source byte bound");
    let length = u64::try_from(text.len()).map_err(|_| exceeded())?;
    *remaining = remaining.checked_sub(length).ok_or_else(exceeded)?;
    let range = uri.range().cloned().ok_or_else(exceeded)?;
    Ok(SourceExcerpt {
        span: SourceUnitSpan {
            unit: uri.without_range(),
            range,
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

fn project_edges(reads: &ReadService, id: &SymbolAddress) -> Vec<SymbolEdge> {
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
            bytes: SOURCE_READ_BYTES_MAX,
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
            symbol: SymbolAddress::parse(symbol).expect("canonical symbol FQDN"),
        })
        .collect()
}

/// The byte ranges of a symbol's declarations, by source unit.
struct ContributionScopes<Unit> {
    scopes: BTreeMap<Unit, Vec<(usize, TextRange)>>,
}

impl<Unit: Ord> ContributionScopes<Unit> {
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
type Place = (Option<ProjectPath>, Option<SourceAddress>, u64);

/// The edges the declarations of one symbol list: every incoming edge of the symbol, since a
/// reference names the symbol and not one declaration, and for each declaration the outgoing
/// edges that occur in it.
struct SymbolContributionEdges<'a> {
    incoming: BTreeSet<EdgeEndpoint<'a>>,
    outgoing: Vec<BTreeSet<EdgeEndpoint<'a>>>,
}

impl<'a> SymbolContributionEdges<'a> {
    /// Selects the edges of `count` declarations in `scopes`; each direction spends its own
    /// edge budget.
    fn select<Unit: Ord + 'a>(
        scopes: &ContributionScopes<Unit>,
        count: usize,
        incoming: impl Iterator<Item = EdgeEndpoint<'a>>,
        outgoing: impl Iterator<Item = (EdgeEndpoint<'a>, &'a Unit, TextRange)>,
    ) -> Self {
        let mut arriving = BTreeSet::new();
        let mut budget = EdgeBudget::default();
        for edge in incoming {
            if !budget.admit(&mut arriving, edge) {
                section_warning(
                    "edges",
                    "the selected contribution edge bound omits some edges",
                );
                break;
            }
        }
        let mut leaving = vec![BTreeSet::new(); count];
        let mut budget = EdgeBudget::default();
        'records: for (edge, unit, occurrence) in outgoing {
            for position in scopes.holding(unit, &occurrence) {
                if !budget.admit(&mut leaving[position], edge) {
                    section_warning(
                        "edges",
                        "the selected contribution edge bound omits some edges",
                    );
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
        declarations: &mut [SymbolContribution],
        locate: &mut impl FnMut(&SymbolAddress) -> Option<Place>,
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

/// [`CONTRIBUTION_EDGES_SHOWN_MAX`] as a count of listed edges.
fn shown_max() -> usize {
    usize::try_from(CONTRIBUTION_EDGES_SHOWN_MAX).unwrap_or(usize::MAX)
}

/// The first [`CONTRIBUTION_EDGES_SHOWN_MAX`] of `edges`, all in `direction`, with their total, every
/// listed symbol placed by `locate`. `None` when there are none.
fn direction_edges(
    direction: TraversalDirection,
    edges: &BTreeSet<EdgeEndpoint<'_>>,
    locate: &mut impl FnMut(&SymbolAddress) -> Option<Place>,
) -> Option<ContributionEdges> {
    if edges.is_empty() {
        return None;
    }
    let listed: Vec<ContributionEdge> = edges
        .iter()
        .take(shown_max())
        .map(|&(_, kind, symbol)| {
            let fqdn = SymbolAddress::parse(symbol).expect("canonical symbol FQDN");
            let (path, unit, line) = match locate(&fqdn) {
                Some((path, unit, line)) => (path, unit, Some(line)),
                None => (None, None, None),
            };
            ContributionEdge {
                kind: ExactKind(kind.to_owned()),
                fqdn,
                path,
                unit,
                line,
            }
        })
        .collect();
    Some(ContributionEdges {
        direction,
        total: u64::try_from(edges.len()).unwrap_or(u64::MAX),
        shown: u64::try_from(listed.len()).unwrap_or(CONTRIBUTION_EDGES_SHOWN_MAX),
        edges: listed,
    })
}

/// Attaches to each declaration of the project symbol `params` reads its first incoming and
/// outgoing edges with their totals, from the edges the `edges` tool reads. Each listed
/// symbol of the same project is placed at its first declaration.
fn project_contribution_edges(
    reads: &ReadService,
    params: &ExactSymbolParams,
    declarations: &mut [SymbolContribution],
) {
    if declarations.is_empty() {
        return;
    }
    let id = &params.fqdn;
    let store = reads.edges();
    if !store.is_complete() {
        section_warning("edges", "the captured index omits some edges");
    }
    let scopes = ContributionScopes::new(declarations.iter().map(|declaration| {
        let span = declaration.binding.span()?;
        Some((
            rift_core::SourceUnitId::from_address(&span.unit).ok()?,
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
    let selected = SymbolContributionEdges::select(&scopes, declarations.len(), incoming, outgoing);
    let mut places: BTreeMap<SymbolAddress, Option<Place>> = BTreeMap::new();
    let mut locate = |fqdn: &SymbolAddress| {
        places
            .entry(fqdn.clone())
            .or_insert_with(|| {
                let exact = ExactSymbolParams {
                    context: params.context.clone(),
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
fn first_place(declaration: rift_protocol::symbol_read::SymbolContribution) -> Place {
    (declaration.path, declaration.unit, declaration.line)
}

/// The locator publication that every attached release section must share.
#[derive(Clone, Copy)]
pub(super) struct ReleaseRead<'read> {
    pub(super) client: &'read GlobalClient,
    pub(super) deadline: RequestDeadline,
    pub(super) publication: &'read rift_protocol::context::PublicationEvidence,
}

impl ReleaseRead<'_> {
    fn accept(self, next: &rift_protocol::context::PublicationEvidence) -> Result<(), ToolFailure> {
        self.publication
            .accept(next)
            .map_err(crate::global::publication_failure)
            .map_err(super::read_failure)
    }
}

pub(super) async fn release_sections(
    read: ReleaseRead<'_>,
    sections: &SymbolSections,
    id: &SymbolAddress,
    found: &mut FoundSymbol,
) -> Result<(), ToolFailure> {
    let revision = &found.revision;
    let registry = found.symbol.registry.as_ref();
    let declarations = &mut found.declarations;
    let sources = async {
        if sections.contains(&SymbolSection::Source) {
            release_sources(read, revision, registry, declarations).await
        } else {
            Ok(())
        }
    };
    let history = async {
        if sections.contains(&SymbolSection::History) {
            release_history(read, id, revision, registry).await
        } else {
            None
        }
    };
    let (sources, history) = tokio::join!(sources, history);
    found.history = history;
    sources
}

/// The edges of each package or runtime symbol of `ids` at one collected `revision`, in
/// request order, read from the global API with one request per direction for the whole
/// list. `None` when neither direction's read answered.
pub(super) async fn release_symbol_edges(
    read: ReleaseRead<'_>,
    ids: &SymbolFqdns,
    revision: &Revision,
    registry: Option<&Registry>,
) -> Option<Vec<Vec<SymbolEdge>>> {
    release_edge_inventories(read, ids, revision, registry)
        .await
        .map(|inventories| {
            inventories
                .iter()
                .map(|inventory| bounded_edges(released_edges(inventory).map(|(edge, _)| edge)))
                .collect()
        })
}

/// Attaches each released declaration's source, read at its selected release. A global API
/// that does not advertise sources answers none; otherwise the answer carries every
/// declaration's source or the read fails.
async fn release_sources(
    read: ReleaseRead<'_>,
    revision: &Revision,
    registry: Option<&Registry>,
    declarations: &mut [SymbolContribution],
) -> Result<(), ToolFailure> {
    use rift_protocol::source_bytes::{
        ReadSourceParams, ReadSourceResult, SourceContent, selected_source_address,
    };
    let ReleaseRead {
        client, deadline, ..
    } = read;
    let failure = crate::server::candidates::read_failure;
    let origin = registry.cloned().map(ReleaseOrigin::from);
    let mut remaining = SOURCE_READ_BYTES_MAX;
    for declaration in declarations.iter_mut() {
        let Some(span) = declaration.binding.span() else {
            continue;
        };
        let uri = selected_source_address(&span, revision, origin.as_ref()).map_err(failure)?;
        let request = ReadSourceParams::bytes(uri);
        let source_read = async { Ok(client.read_source_with_evidence(&request).await) };
        let answer = match within_deadline(deadline, "sources", source_read).await? {
            Ok(answer) => answer,
            Err(error) => {
                let Some(feature) = crate::global::unadvertised_feature(&error) else {
                    return Err(failure(error));
                };
                section_warning(
                    "source",
                    &format!("the global API does not advertise the `{feature}` feature"),
                );
                return Ok(());
            }
        };
        read.accept(&answer.evidence)?;
        let ReadSourceResult::Read(read) = answer.value else {
            return Err(failure(sources_unavailable(
                "the selected release holds no declaration source",
            )));
        };
        let [SourceContent::Text { uri, text, .. }] = read.contents.as_slice() else {
            return Err(failure(sources_unavailable(
                "the selected release holds no declaration text",
            )));
        };
        declaration.source = Some(excerpt(uri, text, &mut remaining).map_err(failure)?);
    }
    Ok(())
}

async fn release_history(
    read: ReleaseRead<'_>,
    id: &SymbolAddress,
    revision: &Revision,
    registry: Option<&Registry>,
) -> Option<SymbolHistory> {
    let ReleaseRead {
        client, deadline, ..
    } = read;
    let request = ExactSymbolParams {
        context: revision.owner()?.with_registry(registry).ok()?,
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
    let answer =
        match within_deadline(deadline, "symbols", client.symbol_with_evidence(&request)).await {
            Ok(answer) => answer,
            Err(error) => {
                section_warning("history", &format!("{error:?}"));
                return None;
            }
        };
    if let Err(error) = read.accept(&answer.evidence) {
        section_warning("history", &format!("{error:?}"));
        return None;
    }
    if let ExactSymbolResult::Found {
        history, warnings, ..
    } = answer.value
    {
        crate::output::log_warnings(&warnings);
        history
    } else {
        section_warning(
            "history",
            "the selected release did not supply symbol history",
        );
        None
    }
}

struct ReleaseAdjacency {
    incoming: Vec<EdgeRecord>,
    outgoing: Vec<EdgeRecord>,
}

/// The adjacency of each symbol of `ids`, in request order: one outgoing and one incoming
/// edge request for the whole list.
async fn release_edge_inventories(
    read: ReleaseRead<'_>,
    ids: &SymbolFqdns,
    revision: &Revision,
    registry: Option<&Registry>,
) -> Option<Vec<ReleaseAdjacency>> {
    let outgoing = Box::pin(release_edges(
        read,
        ids,
        revision,
        registry,
        TraversalDirection::Out,
        None,
    ))
    .await;
    let view = outgoing.as_ref().map(|page| page.view.id.clone());
    let incoming = Box::pin(release_edges(
        read,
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
    read: ReleaseRead<'_>,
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
            release_edge_inventories(read, &ids, &revision, registry.as_ref()).await
        else {
            continue;
        };
        let selections: Vec<_> = members
            .iter()
            .zip(&inventories)
            .map(|(symbol, inventory)| {
                let scopes = ContributionScopes::new(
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
                SymbolContributionEdges::select(
                    &scopes,
                    symbol.declarations.len(),
                    incoming,
                    outgoing,
                )
            })
            .collect();
        let listed: BTreeSet<SymbolAddress> = selections
            .iter()
            .flat_map(SymbolContributionEdges::shown_symbols)
            .filter_map(|symbol| SymbolAddress::parse(symbol).ok())
            .collect();
        let places = release_places(read, listed, &revision, registry.as_ref()).await;
        let mut locate = |fqdn: &SymbolAddress| places.get(fqdn).cloned();
        for (symbol, selected) in members.into_iter().zip(&selections) {
            selected.attach(&mut symbol.declarations, &mut locate);
        }
    }
}

/// The first declaration of each of `fqdns` at one release, read in requests of at most
/// [`SYMBOL_FQDNS_MAX`] symbols; a symbol whose read fails has no place.
async fn release_places(
    read: ReleaseRead<'_>,
    fqdns: BTreeSet<SymbolAddress>,
    revision: &Revision,
    registry: Option<&Registry>,
) -> BTreeMap<SymbolAddress, Place> {
    let ReleaseRead {
        client, deadline, ..
    } = read;
    let mut places = BTreeMap::new();
    let Some(context) = revision
        .owner()
        .and_then(|owner| owner.with_registry(registry).ok())
    else {
        return places;
    };
    let fqdns: Vec<_> = fqdns.into_iter().collect();
    for chunk in fqdns.chunks(SYMBOL_FQDNS_MAX) {
        let Ok(ids) = SymbolFqdns::new(chunk.to_vec()) else {
            continue;
        };
        let request = ExactSymbolsParams {
            context: context.clone(),
            fqdn: ids,
            registry: registry.cloned(),
            include: SymbolInclude::default(),
            revision: Some(revision.clone()),
            page: 1,
            max_results: 1,
        };
        match within_deadline(deadline, "symbols", client.symbols_with_evidence(&request)).await {
            Ok(answer) => {
                if let Err(error) = read.accept(&answer.evidence) {
                    section_warning("edges", &format!("{error:?}"));
                    continue;
                }
                for (fqdn, exact) in chunk.iter().zip(answer.value.symbols) {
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

async fn release_edges(
    read: ReleaseRead<'_>,
    ids: &SymbolFqdns,
    revision: &Revision,
    registry: Option<&Registry>,
    direction: TraversalDirection,
    view: Option<CapturedViewId>,
) -> Option<EdgeSearchPage> {
    let ReleaseRead {
        client, deadline, ..
    } = read;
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
        bytes_max: SOURCE_READ_BYTES_MAX,
    };
    match within_deadline(deadline, "edges", client.edge_pages(&request, limits)).await {
        Ok(EdgeSearchResult::Page(page)) => {
            let evidence = rift_protocol::context::PublicationEvidence::new(
                &page.analyzer_revision,
                &page.corpus_revision,
            );
            if let Err(error) = evidence
                .map_err(crate::global::publication_failure)
                .map_err(super::read_failure)
                .and_then(|evidence| read.accept(&evidence))
            {
                section_warning("edges", &format!("{error:?}"));
                return None;
            }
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

    const SYMBOL: &str = "rift://symbol/rust/app/known";
    const NEIGHBOR: &str = "rift://symbol/rust/app/helper";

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
        let key = rift_protocol::identity::SymbolAddress::parse(target.as_str())?;

        let edges = project_edges(&reads, &target);
        assert_eq!(
            edges.len(),
            store.incoming(&key).len() + store.outgoing(&key).len()
        );
        let params: ExactSymbolParams = serde_json::from_value(json!({"fqdn": target.as_str()}))?;
        let answer = project_symbol(&reads, &params, &SymbolSections::new(), true, false)?;
        let SymbolResult::Found(found) = answer else {
            return Err("known symbol".into());
        };
        assert!(!found.declarations.is_empty());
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
    fn excerpts_keep_the_selected_address_and_refuse_past_the_byte_bound() -> Result<(), RiftError>
    {
        let uri = SourceAddress::parse(
            "rift://source?namespace=local&revision=0123456789abcdef0123456789abcdef01234567&path=lib.rs#7-13",
        )?;
        let mut remaining = 8;
        let selected = excerpt(&uri, "beacon", &mut remaining)?;
        assert_eq!(selected.span.unit, uri.without_range());
        assert_eq!(selected.span.range, TextRange { start: 7, end: 13 });
        assert_eq!(selected.text, "beacon");
        assert_eq!(remaining, 2);
        assert!(excerpt(&uri, "beacon", &mut remaining).is_err());
        assert!(excerpt(&uri.without_range(), "", &mut 8).is_err());
        Ok(())
    }

    #[test]
    fn a_declaration_without_edges_lists_no_direction() {
        let mut locate = |_: &SymbolAddress| -> Option<Place> { None };
        let empty = BTreeSet::new();
        assert!(direction_edges(TraversalDirection::In, &empty, &mut locate).is_none());
        let scopes = ContributionScopes::<String>::new(std::iter::once(None));
        let selected =
            SymbolContributionEdges::select(&scopes, 1, std::iter::empty(), std::iter::empty());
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
        let scopes = ContributionScopes::new(std::iter::once(Some((
            unit.clone(),
            TextRange { start: 0, end: 10 },
        ))));
        let selected = SymbolContributionEdges::select(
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
            bytes: SOURCE_READ_BYTES_MAX,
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
    fn occurrences_outside_a_contribution_do_not_spend_its_budget() {
        let unit = SourceAddress::local_file("lib.rs").expect("local file");
        let scopes = ContributionScopes::new(std::iter::once(Some((
            unit.clone(),
            TextRange { start: 0, end: 2 },
        ))));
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
        let selected = SymbolContributionEdges::select(&scopes, 1, std::iter::empty(), records);
        let [edges] = selected.outgoing.as_slice() else {
            panic!("one source")
        };
        let selected_edges = edges.iter().copied().collect::<Vec<_>>();
        let [(direction, _kind, symbol)] = selected_edges.as_slice() else {
            panic!("one occurrence belongs to the contribution")
        };
        assert_eq!(*direction, TraversalDirection::Out);
        assert_eq!(*symbol, NEIGHBOR);
    }

    #[test]
    fn a_release_page_from_another_corpus_does_not_join_the_answer() -> Result<(), serde_json::Error>
    {
        let outgoing: EdgeSearchPage = serde_json::from_value(json!({
            "groups":[{"seed":SYMBOL,"edges":[
                {"id":"a".repeat(8),"edge":{"from":SYMBOL,"to":NEIGHBOR,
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
