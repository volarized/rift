//! Kept declarations are a fallback for absent indexed declarations.

use super::super::graph_query::edges::retained::EngineTargetReads;
use super::super::graph_query::installed::InstalledAnalyses;
use crate::server::{ResolvedWorkspace, RiftMcp, ToolFailure};
use rift_protocol::mcp_symbol::{SymbolCandidateReads, SymbolsRequest};
use rift_protocol::read::{Pagination, SourceAddress, TraversalDirection};
use rift_protocol::symbol_read::{SymbolCandidatesParams, SymbolCandidatesResult};
use std::sync::Arc;

impl RiftMcp {
    pub(super) async fn remote_edges_with_kept(
        &self,
        resolved: ResolvedWorkspace,
        mut params: rift_protocol::mcp_edges::EdgesRequest,
        cut: super::EdgeCut,
        deadline: crate::server::RequestDeadline,
    ) -> Result<crate::output::Json<rift_protocol::mcp_edges::EdgesResult>, ToolFailure> {
        let direction = params.direction;
        let first_page = params.page == 1 && params.edge_cursor.is_none();
        let mut indexed =
            super::remote_edges::read(self, &resolved, params.clone(), deadline).await;
        if let Ok(answer) = &mut indexed {
            self.declare_kept(&resolved, &params, answer).await;
        }
        if direction == Some(TraversalDirection::Out) || !first_page {
            return indexed.map(crate::output::Json);
        }
        params.direction = Some(TraversalDirection::In);
        let kept = Box::pin(self.kept_incoming(resolved, params, cut, deadline)).await;
        match (indexed, kept) {
            (Ok(mut answer), kept) => {
                if let Some(kept) = kept {
                    append_incoming(&mut answer, kept);
                }
                Ok(crate::output::Json(answer))
            }
            (Err(_), Some(kept)) if direction.is_some() && kept.symbols.iter().all(has_edges) => {
                Ok(crate::output::Json(kept))
            }
            (Err(error), _) => Err(error),
        }
    }

    /// The incoming edges earlier answers kept for the asked declarations, when there are any.
    /// A read of them that fails is logged and leaves the answer of the index as it is.
    async fn kept_incoming(
        &self,
        resolved: ResolvedWorkspace,
        params: rift_protocol::mcp_edges::EdgesRequest,
        cut: super::EdgeCut,
        deadline: crate::server::RequestDeadline,
    ) -> Option<rift_protocol::mcp_edges::EdgesResult> {
        let read = async {
            if !self.retained_edge_selection(&resolved, &params).await? {
                return Ok(None);
            }
            let evidence = self.edge_evidence(resolved, &params, cut, deadline).await?;
            let answer = self
                .evident_edges(&evidence, params, cut, deadline)
                .await?
                .0;
            Ok::<_, ToolFailure>(Some(answer))
        };
        if let Ok(kept) = read.await {
            kept.filter(|kept| kept.symbols.iter().any(has_edges))
        } else {
            log_unread_records("incoming edges");
            None
        }
    }

    /// Gives each asked address without a declaration in `answer` the installed ones an earlier
    /// answer printed: it exists as long as their files stay, also where no kept edge applies.
    /// A read that fails is logged and changes nothing.
    pub(super) async fn declare_kept(
        &self,
        resolved: &ResolvedWorkspace,
        params: &rift_protocol::mcp_edges::EdgesRequest,
        answer: &mut rift_protocol::mcp_edges::EdgesResult,
    ) {
        let missing = answer.symbols.iter_mut();
        let missing = missing
            .filter(|symbol| symbol.pagination.total == 0 && symbol.unreadable.is_none())
            .collect::<Vec<_>>();
        if missing.is_empty() {
            return;
        }
        let requests = missing.iter().map(|symbol| params.candidate(&symbol.fqdn));
        let requests = requests.collect::<Vec<_>>();
        let libraries = missing
            .iter()
            .map(|symbol| symbol.library.is_some())
            .collect::<Vec<_>>();
        let capture = Arc::clone(&resolved.published.engine_inventory);
        let checked = EngineTargetReads::checks();
        let kept = self
            .lanes
            .read
            .run("kept edge declarations", move || {
                let kept = capture.targets.select(&requests).current(&checked);
                let mut closest = Vec::new();
                for (request, library) in requests.iter().zip(libraries) {
                    let mut names = Vec::new();
                    if library {
                        let nearby = capture.targets.nearby(request);
                        let current = capture.targets.select(&nearby).current(&checked);
                        for candidate in nearby {
                            if current
                                .records()
                                .any(|record| record.address == candidate.fqdn)
                            {
                                names.push(candidate.fqdn);
                            }
                        }
                    }
                    closest.push(names);
                }
                Ok((kept.records().cloned().collect::<Vec<_>>(), closest))
            })
            .await;
        let Ok((kept, closest)) = kept else {
            log_unread_records("declarations");
            return;
        };
        for (symbol, names) in missing.into_iter().zip(closest) {
            if !names.is_empty() {
                symbol.library = None;
                symbol.closest = names;
            }
            let declared = kept.iter().filter(|record| record.address == symbol.fqdn);
            let sources = declared
                .map(|record| record.source.clone())
                .collect::<Vec<_>>();
            if sources.is_empty() {
                continue;
            }
            symbol.pagination = Pagination::new(params.page, params.max_results, 1);
            symbol.closest.clear();
            symbol.library = None;
            symbol.unreadable = None;
            if params.page == 1 {
                symbol
                    .candidates
                    .push(rift_protocol::mcp_edges::CandidateEdges {
                        binding: None,
                        sources,
                        edges: Vec::new(),
                    });
            }
        }
    }

    pub(in crate::server) async fn retained_claims(
        &self,
        resolved: &ResolvedWorkspace,
        requests: &[SymbolCandidatesParams],
    ) -> Result<rift_index::ProviderClaims, rift_error::RiftError> {
        let capture = Arc::clone(&resolved.published.engine_inventory);
        let requests = requests.to_vec();
        let checked = EngineTargetReads::checks();
        self.lanes
            .read
            .run("retained incoming claims", move || {
                Ok(capture.targets.select(&requests).current(&checked).claims())
            })
            .await
    }

    pub(in crate::server) async fn retained_flow_claims(
        &self,
        resolved: &ResolvedWorkspace,
        params: &rift_protocol::mcp_flows::FlowsToolParams,
    ) -> Result<rift_index::ProviderClaims, rift_error::RiftError> {
        let capture = Arc::clone(&resolved.published.engine_inventory);
        let reads = Arc::clone(&resolved.published.reads);
        let params = params.clone();
        let checked = EngineTargetReads::checks();
        self.lanes
            .read
            .run("retained flow claims", move || {
                let mut claims = capture.targets.flow(&params).current(&checked).claims();
                if !has_local_endpoint(&reads, &params)? {
                    claims.rows.clear();
                    claims.coverage.clear();
                }
                Ok(claims)
            })
            .await
    }

    pub(super) async fn retained_edge_selection(
        &self,
        resolved: &ResolvedWorkspace,
        params: &rift_protocol::mcp_edges::EdgesRequest,
    ) -> Result<bool, ToolFailure> {
        if params.direction != Some(TraversalDirection::In) {
            return Ok(false);
        }
        let requests = params
            .fqdn
            .iter()
            .map(|fqdn| params.candidate(fqdn))
            .collect::<Vec<_>>();
        let capture = Arc::clone(&resolved.published.engine_inventory);
        let checked = EngineTargetReads::checks();
        self.lanes
            .read
            .run("retained edge selection", move || {
                Ok(!capture
                    .targets
                    .select(&requests)
                    .current(&checked)
                    .records()
                    .collect::<Vec<_>>()
                    .is_empty())
            })
            .await
            .map_err(super::read_failure)
    }

    pub(super) async fn retained_flow_selection(
        &self,
        resolved: &ResolvedWorkspace,
        params: &rift_protocol::mcp_flows::FlowsToolParams,
    ) -> Result<bool, ToolFailure> {
        if !params.context.is_local() {
            return Ok(false);
        }
        let capture = Arc::clone(&resolved.published.engine_inventory);
        let reads = Arc::clone(&resolved.published.reads);
        let params = params.clone();
        let checked = EngineTargetReads::checks();
        self.lanes
            .read
            .run("retained flow selection", move || {
                let kept = capture.targets.flow(&params).current(&checked);
                Ok(kept.records().next().is_some() && has_local_endpoint(&reads, &params)?)
            })
            .await
            .map_err(super::read_failure)
    }

    /// The kept declarations of `params`. A read of them that fails is logged and leaves the
    /// answer without them.
    pub(super) async fn kept_symbols(
        &self,
        resolved: &ResolvedWorkspace,
        params: &SymbolsRequest,
    ) -> Option<SymbolCandidateReads> {
        let kept = self.retained_symbol_reads(resolved, params).await;
        if kept.is_err() {
            log_unread_records("declarations");
        }
        kept.ok()
    }

    async fn retained_symbol_reads(
        &self,
        resolved: &ResolvedWorkspace,
        params: &SymbolsRequest,
    ) -> Result<SymbolCandidateReads, ToolFailure> {
        let capture = Arc::clone(&resolved.published);
        let params = params.clone();
        let kept = Arc::clone(&self.installed_analyses);
        let tree = self.root.clone();
        let checks = EngineTargetReads::checks();
        self.lanes
            .read
            .run_while_awaited("retained declarations", move |ended| {
                let accepted = capture
                    .configuration
                    .accepted_for_tool(crate::server::wire::ErrorPhase::Read)
                    .map_err(|_| super::super::graph_query::edges::coverage_failure())?;
                let requests = params
                    .fqdn
                    .iter()
                    .map(|fqdn| params.candidate(fqdn))
                    .collect::<Vec<_>>();
                let checked = capture
                    .engine_inventory
                    .targets
                    .select(&requests)
                    .current(&checks);
                let mut analyses = InstalledAnalyses::default();
                let mut symbols = Vec::new();
                for request in &requests {
                    let found = checked
                        .records()
                        .filter(|record| record.address == request.fqdn)
                        .filter_map(|record| {
                            analyses.reread(
                                record,
                                &kept,
                                &tree,
                                &accepted,
                                &capture.engine_inventory.refusals,
                            )
                        })
                        .map(|target| target.candidate())
                        .collect::<Result<Vec<_>, _>>()?;
                    // The installed file and the global index can each have named one declaration.
                    let mut candidates = Vec::with_capacity(found.len());
                    for candidate in found {
                        if !candidates.contains(&candidate) {
                            candidates.push(candidate);
                        }
                    }
                    let pagination = Pagination::new(
                        params.page,
                        params.max_results,
                        u64::try_from(candidates.len()).unwrap_or(u64::MAX),
                    );
                    let candidates = candidates
                        .into_iter()
                        .skip(pagination.offset())
                        .take(usize::try_from(params.max_results).unwrap_or(usize::MAX))
                        .collect();
                    symbols.push(SymbolCandidatesResult {
                        fqdn: request.fqdn.clone(),
                        candidates,
                        pagination,
                        undeclared: false,
                        library: None,
                        unreadable: None,
                        closest: Vec::new(),
                    });
                }
                if params.context.is_package()
                    && params.source.is_none()
                    && params.binding.is_none()
                {
                    super::uses::explain(
                        &capture.reads,
                        &params,
                        &mut symbols,
                        &checked.claims(),
                        &|| ended.is_cancelled(),
                    )?;
                }
                Ok(SymbolCandidateReads {
                    context: None,
                    revision: capture.reads.served_revision()?,
                    symbols,
                    warnings: Vec::new(),
                })
            })
            .await
            .map_err(super::read_failure)
    }

    pub(in crate::server) async fn retained_source(
        &self,
        resolved: &ResolvedWorkspace,
        source: &SourceAddress,
    ) -> Result<Option<Arc<String>>, rift_error::RiftError> {
        let capture = Arc::clone(&resolved.published);
        let source = source.clone();
        let tree = self.root.clone();
        let kept = Arc::clone(&self.installed_analyses);
        let checks = EngineTargetReads::checks();
        self.lanes
            .read
            .run("retained source", move || {
                let accepted = capture
                    .configuration
                    .accepted_for_tool(crate::server::wire::ErrorPhase::Read)
                    .map_err(|_| super::super::graph_query::edges::coverage_failure())?;
                let checked = capture
                    .engine_inventory
                    .targets
                    .at_source(&source)
                    .current(&checks);
                // The global index alone holds the text of a place it named: the installed file
                // of that release can be edited.
                if checked.records().any(|record| record.is_published) {
                    return Ok(None);
                }
                let mut analyses = InstalledAnalyses::default();
                let mut targets = checked.records().filter_map(|record| {
                    analyses.reread(
                        record,
                        &kept,
                        &tree,
                        &accepted,
                        &capture.engine_inventory.refusals,
                    )
                });
                let Some(first) = targets.next() else {
                    return Ok(None);
                };
                Ok(targets
                    .all(|target| target.same_origin(&first))
                    .then(|| Arc::clone(&first.source)))
            })
            .await
    }
}

fn has_edges(symbol: &rift_protocol::mcp_edges::SymbolEdgesResult) -> bool {
    symbol
        .candidates
        .iter()
        .any(|candidate| !candidate.edges.is_empty())
}

fn log_unread_records(records: &str) {
    rift_tracing::debug!(
        component = "edges",
        records,
        "kept installed records could not be read; the answer goes on without them"
    );
}

fn has_local_endpoint(
    reads: &rift_server::ReadService,
    params: &rift_protocol::mcp_flows::FlowsToolParams,
) -> Result<bool, rift_error::RiftError> {
    use rift_protocol::mcp_flows::FlowEndpoint;
    for endpoint in [&params.from, &params.to] {
        if let Some(source) = endpoint.source() {
            if source.namespace() == rift_protocol::identity::SourceNamespace::Local {
                return Ok(true);
            }
            continue;
        }
        let mut request = match endpoint {
            FlowEndpoint::Symbol(symbol) => {
                super::super::graph_query::edges::claims::flow_request(symbol.clone())
            }
            FlowEndpoint::Selection(selected) => {
                let mut request =
                    super::super::graph_query::edges::claims::flow_request(selected.fqdn.clone());
                request.binding.clone_from(&selected.binding);
                request
            }
            FlowEndpoint::Source(_) => continue,
        };
        request.source = endpoint.source().cloned();
        if reads
            .workspace_index()
            .symbol_candidates(&request)?
            .contributions()
            .next()
            .is_some()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn remote_selection(
    request: &SymbolCandidatesParams,
    claims: &rift_index::ProviderClaims,
) -> bool {
    request.source.as_ref().is_some_and(|source| {
        source.namespace() != rift_protocol::identity::SourceNamespace::Local
            && claims.rows.iter().any(|row| {
                row.to == request.fqdn
                    && row.target_source.as_ref().is_some_and(|span| {
                        span.unit.with_range(span.range.clone()).is_ok_and(|found| {
                            SymbolCandidatesParams::accepts_selected_source(source, &found)
                        })
                    })
            })
    })
}

#[cfg(test)]
pub(super) fn remember_raw(answer: &rift_protocol::mcp_edges::EdgesResult) {
    let mut printed = Vec::new();
    for edge in answer
        .symbols
        .iter()
        .flat_map(|symbol| &symbol.candidates)
        .flat_map(|candidate| &candidate.edges)
    {
        for entry in &edge.entries {
            printed.push((edge.to.clone(), entry.target_source.clone()));
        }
    }
    EngineTargetReads::printed(&printed);
}

pub(super) fn remember_flows(answer: &rift_protocol::mcp_flows::FlowsToolResult) {
    if let rift_protocol::mcp_flows::FlowsToolResult::Flows { flows, .. } = answer {
        EngineTargetReads::printed(
            &flows
                .iter()
                .flat_map(|flow| &flow.steps)
                .map(|step| (step.symbol.clone(), step.source.clone()))
                .collect::<Vec<_>>(),
        );
    }
}

pub(super) fn remember_edges(answer: &rift_protocol::mcp_edges::EdgesToolResult) {
    let printed = answer
        .symbols
        .iter()
        .flat_map(|symbol| [&symbol.edges.incoming, &symbol.edges.outgoing])
        .flatten()
        .flat_map(|page| &page.items)
        .map(|item| (item.symbol.clone(), item.target.clone()))
        .collect::<Vec<_>>();
    EngineTargetReads::printed(&printed);
}

// A source selection, rather than a spelling, establishes which candidate receives claims.
fn append_incoming(
    answer: &mut rift_protocol::mcp_edges::EdgesResult,
    incoming: rift_protocol::mcp_edges::EdgesResult,
) {
    for incoming in incoming.symbols {
        let Some(symbol) = answer
            .symbols
            .iter_mut()
            .find(|symbol| symbol.fqdn == incoming.fqdn)
        else {
            continue;
        };
        for candidate in incoming.candidates {
            // Kept callers of an address the project does not declare name no source of it.
            let known = symbol.candidates.iter_mut().find(|known| {
                candidate.sources.is_empty()
                    || known.binding == candidate.binding && known.sources == candidate.sources
            });
            if let Some(known) = known {
                for mut edge in candidate.edges {
                    // A use by another name the project writes reaches this declaration too.
                    if candidate.sources.is_empty() {
                        edge.to.clone_from(&symbol.fqdn);
                    }
                    if !known.edges.contains(&edge) {
                        known.edges.push(edge);
                    }
                }
            } else {
                symbol.candidates.push(candidate);
                symbol.pagination.total = symbol.pagination.total.saturating_add(1);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::append_incoming;
    use rift_protocol::mcp_edges::EdgesResult;
    use serde_json::json;

    const GREET: &str = "rift://symbol/python/greeting/core#greet";
    const WRITTEN: &str = "rift://symbol/python/greeting#greet";

    fn answer(sources: &[&str], edges: &[serde_json::Value]) -> serde_json::Result<EdgesResult> {
        serde_json::from_value(json!({
            "revision": "aaaaaaaaaaaaaaaa.1",
            "symbols": [{
                "fqdn": GREET,
                "candidates": [{"sources": sources, "edges": edges}],
                "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": 1}
            }]
        }))
    }

    /// Kept callers without a declaration join the one the index names, each once, also those
    /// that write another name of it.
    #[test]
    fn kept_callers_join_the_declaration_of_the_index() -> serde_json::Result<()> {
        let caller = |name: &str, to: &str| {
            json!({
                "from": "rift://source?namespace=local&path=app.py#0-48",
                "from_symbol": format!("rift://symbol/python/app#{name}"),
                "to": to, "kind": "calls", "kinds": ["calls"],
                "entries": [{"range": {"start": 30, "end": 36}, "derivation": "resolution"}]
            })
        };
        let declared = ["rift://source?namespace=local&path=core.py#0-30"];
        let mut indexed = answer(&declared, &[caller("first", GREET)])?;
        let kept = answer(&[], &[caller("first", GREET), caller("second", WRITTEN)])?;
        append_incoming(&mut indexed, kept);
        let expected = answer(
            &declared,
            &[caller("first", GREET), caller("second", GREET)],
        )?;
        assert_eq!(indexed, expected);
        Ok(())
    }
}
