//! Project and release edges read through the existing edge transport.

use std::collections::BTreeSet;

use rift_cloud_client::{GlobalClient, edges::EdgeReadLimits};
use rift_error::RiftError;
use rift_protocol::edge_read::{
    EdgeInclude, EdgeRecord, EdgeSearchPage, EdgeSearchRequest, EdgeSearchResult, EdgeSelection,
};
use rift_protocol::identity::{Registry, SymbolNamespace};
use rift_protocol::mcp_edges::{SYMBOL_EDGES_MAX, SymbolEdge, SymbolEdges};
use rift_protocol::read::{
    ExactKind, PackageIdentity, RuntimeIdentity, SOURCE_READ_BYTES_MAX, SourceUnitSpan, SymbolFqdn,
    SymbolInclude, TraversalDirection,
};
use rift_protocol::revision::{Revision, RevisionPoint};
use rift_protocol::symbol_read::{
    CapturedViewId, ExactSymbolParams, ExactSymbolResult, SymbolFqdns,
};
use rift_server::ReadService;

use super::{super::ToolFailure, within_deadline};
use crate::server::RequestDeadline;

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
            symbol: SymbolFqdn::parse(symbol).expect("canonical symbol FQDN"),
        })
        .collect()
}

/// The locator publication that every attached release section must share.
#[derive(Clone, Copy)]
pub(super) struct ReleaseRead<'read> {
    pub(super) client: &'read GlobalClient,
    pub(super) deadline: RequestDeadline,
    pub(super) publication: Option<&'read rift_protocol::context::PublicationEvidence>,
}

impl ReleaseRead<'_> {
    fn accept(
        self,
        next: Option<&rift_protocol::context::PublicationEvidence>,
    ) -> Result<(), ToolFailure> {
        rift_protocol::context::PublicationAgreement::Read(self.publication.cloned())
            .observe(next)
            .map_err(crate::global::publication_failure)
            .map_err(super::read_failure)
    }
}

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
                .and_then(|evidence| read.accept(Some(&evidence)))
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
        let answer = project_symbol_edges(&reads, &target, None)?;
        assert_eq!(answer.edges().len(), edges.len());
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
        assert!(bounded_edges(std::iter::empty()).is_empty());
        let only = bounded_edges(std::iter::once((
            TraversalDirection::Out,
            "calls",
            NEIGHBOR,
        )));
        assert_eq!(only.len(), 1);
        assert_eq!(only[0].direction, TraversalDirection::Out);
        assert_eq!(only[0].symbol.as_str(), NEIGHBOR);
    }

    #[test]
    fn each_direction_spends_its_own_edge_budget() {
        let callers: Vec<String> = (0..=SYMBOL_EDGES_MAX)
            .map(|index| format!("{NEIGHBOR}{index}"))
            .collect();
        let incoming = bounded_edges(
            callers
                .iter()
                .map(|caller| (TraversalDirection::In, "calls", caller.as_str())),
        );
        let outgoing = bounded_edges(std::iter::once((
            TraversalDirection::Out,
            "calls",
            NEIGHBOR,
        )));
        assert!(incoming.len() < callers.len(), "the bound stops `in`");
        assert_eq!(outgoing.len(), 1);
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
    fn a_release_page_from_another_corpus_does_not_join_the_answer() -> Result<(), serde_json::Error>
    {
        let outgoing: EdgeSearchPage = serde_json::from_value(json!({
            "groups":[{"seed":SYMBOL,"complete":true,"edges":[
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
