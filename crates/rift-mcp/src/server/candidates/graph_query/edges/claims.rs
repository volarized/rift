//! Language engine and server claims of one edges read, at the inventory boundary.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_error::RiftError;
use rift_index::ProviderClaims;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::index::StoredEdge;
use rift_protocol::read::{EdgeKind, EdgeProvider, TraversalDirection};
use rift_protocol::symbol_read::SymbolCandidatesParams;
use rift_protocol::symbol_read::SymbolUnavailableReason;

use super::super::super::super::{RequestDeadline, ResolvedWorkspace, RiftMcp};

/// Kinds a language engine answers from its inventory, apart from calls and references.
const INVENTORY_KINDS: [EdgeKind; 3] = [EdgeKind::Extends, EdgeKind::Implements, EdgeKind::HasType];

#[cfg(test)]
tokio::task_local! {
    /// Counts the walks one request makes for the addresses it asks engines about.
    static INPUT_WALKS: Arc<std::sync::atomic::AtomicUsize>;
}

/// Queue only new addresses on the far side of this batch of engine claims.
fn flow_neighbors<'a>(
    edges: impl IntoIterator<Item = (&'a SymbolAddress, &'a SymbolAddress)>,
    direction: TraversalDirection,
    acquired: &BTreeSet<SymbolAddress>,
    budget: &rift_provider::traversal::FlowBudget,
) -> Result<BTreeSet<SymbolAddress>, SymbolUnavailableReason> {
    let mut pending = BTreeSet::new();
    for (from, to) in edges {
        budget.charge(0)?;
        let address = match direction {
            TraversalDirection::Out => to,
            TraversalDirection::In => from,
        };
        if !acquired.contains(address) && !pending.contains(address) {
            budget.charge(4 * std::mem::size_of::<SymbolAddress>() + address.as_str().len())?;
            pending.insert(address.clone());
        }
    }
    Ok(pending)
}

impl RiftMcp {
    /// Acquires engine claims of every input reachable from a flow's start. New engine
    /// targets join the next round; each address is acquired once. Where no engine can be
    /// asked, there is nothing to walk for. The inputs end with the time of the walk itself,
    /// which then answers for the bound.
    pub(in crate::server) async fn flow_provider_claims(
        &self,
        resolved: &ResolvedWorkspace,
        request: &rift_protocol::mcp_flows::FlowsToolParams,
        deadline: RequestDeadline,
        direction: TraversalDirection,
        budget: rift_provider::traversal::FlowBudget,
    ) -> Result<ProviderClaims, RiftError> {
        let inputs_end = deadline.walk_end(resolved.capture_elapsed).into_std();
        let mut claims = self.retained_flow_claims(resolved, request).await?;
        if !self
            .engine_pool_for(&resolved.published)
            .await
            .serves_a_language()
        {
            return Ok(claims);
        }
        let mut acquired = BTreeSet::new();
        let (seeds, held) = self
            .flow_seeds(resolved, request, inputs_end, direction, claims)
            .await?;
        claims = held;
        let Some(mut pending) = seeds else {
            return Ok(claims);
        };
        budget
            .charge(rift_protocol::retained_bytes(&claims.rows))
            .map_err(|_| rift_server::ReadService::flow_bound(request, Some(inputs_end)))?;
        let bound = |_| rift_server::ReadService::flow_bound(request, Some(inputs_end));
        pending.extend(
            flow_neighbors(
                claims.rows.iter().map(|edge| (&edge.from, &edge.to)),
                direction,
                &acquired,
                &budget,
            )
            .map_err(bound)?,
        );
        while !pending.is_empty() {
            #[cfg(test)]
            let _ = INPUT_WALKS
                .try_with(|walks| walks.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
            let (addresses, seen) = self
                .flow_addresses(
                    resolved,
                    request,
                    inputs_end,
                    direction,
                    budget.clone(),
                    (pending, acquired),
                )
                .await?;
            acquired = seen;
            let requests = addresses.into_iter().map(flow_request).collect::<Vec<_>>();
            let next = self
                .provider_claims_by(
                    resolved,
                    &requests,
                    &[direction],
                    tokio::time::Instant::from_std(inputs_end),
                )
                .await?;
            budget
                .charge(rift_protocol::retained_bytes(next.rows.iter()))
                .map_err(|_| rift_server::ReadService::flow_bound(request, Some(inputs_end)))?;
            pending = flow_neighbors(
                next.rows.iter().map(|edge| (&edge.from, &edge.to)),
                direction,
                &acquired,
                &budget,
            )
            .map_err(bound)?;
            claims.declared.extend(next.declared);
            claims.refusals.extend(next.refusals);
            claims.rows.extend(next.rows);
            for (provider, covered) in next.coverage {
                *claims.coverage.entry(provider).or_insert(true) &= covered;
            }
        }
        Ok(claims)
    }

    async fn flow_addresses(
        &self,
        resolved: &ResolvedWorkspace,
        request: &rift_protocol::mcp_flows::FlowsToolParams,
        inputs_end: std::time::Instant,
        direction: TraversalDirection,
        allowance: rift_provider::traversal::FlowBudget,
        (mut pending, mut acquired): (BTreeSet<SymbolAddress>, BTreeSet<SymbolAddress>),
    ) -> Result<(Vec<SymbolAddress>, BTreeSet<SymbolAddress>), RiftError> {
        let reads = Arc::clone(&resolved.published.reads);
        let prepare =
            crate::blocking::flow_uses(reads.workspace_index_handle(), inputs_end, request);

        let params = request.clone();
        self.lanes
            .read
            .run_prepared_while_awaited("flow inputs", prepare, move |token| {
                use rift_provider::traversal::FlowEvidence as _;
                let mut addresses = Vec::new();
                let bound = |_| rift_server::ReadService::flow_bound(&params, Some(inputs_end));
                let context = reads.local_context()?;
                let cancelled = || token.is_cancelled() || std::time::Instant::now() >= inputs_end;
                let mut evidence =
                    rift_index::OccurrenceFlowEvidence::new(reads.workspace_index(), &context)
                        .map_err(bound)?
                        .ending_at(Some(inputs_end))
                        .guarded(allowance.clone(), &cancelled);

                while let Some(address) = pending.pop_first() {
                    if acquired.contains(&address) {
                        continue;
                    }
                    allowance
                        .charge(4 * std::mem::size_of::<SymbolAddress>() + address.as_str().len())
                        .map_err(bound)?;
                    acquired.insert(address.clone());
                    let mut visits = evidence.fqdn_visits(&address).map_err(bound)?;
                    if visits.is_empty() && direction == TraversalDirection::In {
                        visits = evidence.outside_visits(&address).map_err(bound)?;
                    }
                    addresses.push(address);
                    for visit in visits {
                        for row in evidence.claims(&visit, direction).map_err(bound)?.records {
                            let next = match direction {
                                TraversalDirection::Out => row.target.symbol,
                                TraversalDirection::In => {
                                    let Some(owner) = row.owner else { continue };
                                    owner.symbol
                                }
                            };
                            if !acquired.contains(&next) {
                                pending.insert(next);
                            }
                        }
                    }
                }
                Ok((addresses, acquired))
            })
            .await
    }

    async fn flow_seeds(
        &self,
        resolved: &ResolvedWorkspace,
        request: &rift_protocol::mcp_flows::FlowsToolParams,
        inputs_end: std::time::Instant,
        direction: TraversalDirection,
        mut claims: ProviderClaims,
    ) -> Result<(Option<BTreeSet<SymbolAddress>>, ProviderClaims), RiftError> {
        let start = match direction {
            TraversalDirection::Out => &request.from,
            TraversalDirection::In => &request.to,
        };
        let pending = match start {
            rift_protocol::mcp_flows::FlowEndpoint::Symbol(symbol) => {
                BTreeSet::from([symbol.clone()])
            }
            rift_protocol::mcp_flows::FlowEndpoint::Selection(selected) => {
                BTreeSet::from([selected.fqdn.clone()])
            }
            rift_protocol::mcp_flows::FlowEndpoint::Source(_) => {
                let reads = Arc::clone(&resolved.published.reads);
                let params = request.clone();
                let prepare =
                    crate::blocking::flow_uses(reads.workspace_index_handle(), inputs_end, request);
                let (inputs, held) = self
                    .lanes
                    .read
                    .run_prepared_while_awaited("flow source", prepare, move |_| {
                        Ok((
                            reads.flow_inputs(&params, &claims, Some(inputs_end)),
                            claims,
                        ))
                    })
                    .await?;
                claims = held;
                match inputs {
                    Ok(inputs) => inputs,
                    Err(SymbolUnavailableReason::ResultBound) => {
                        return Err(rift_server::ReadService::flow_bound(
                            request,
                            Some(inputs_end),
                        ));
                    }
                    Err(_) => return Ok((None, claims)),
                }
            }
        };
        Ok((Some(pending), claims))
    }

    /// [`Self::provider_claims`], ended at `end`: the engines stop there on their own, but the
    /// comparison of the tree after them does not. A read that asks no engine waits for nothing,
    /// so it answers even when `end` is past.
    pub(in crate::server) async fn provider_claims_by(
        &self,
        resolved: &ResolvedWorkspace,
        requests: &[SymbolCandidatesParams],
        directions: &[TraversalDirection],
        end: tokio::time::Instant,
    ) -> Result<ProviderClaims, RiftError> {
        let claims = Box::pin(self.provider_claims(resolved, requests, directions, end));
        let time = end.saturating_duration_since(tokio::time::Instant::now());
        crate::blocking::answered_by(end, claims)
            .await
            .unwrap_or_else(|late| {
                Err(match late {
                    crate::blocking::Late::Queued => super::super::late_failure(late, time),
                    crate::blocking::Late::Working => {
                        rift_error::errors::server::read_unavailable()
                            .operation("engine references")
                            .detail(
                                "reading the edges from the language server took longer than \
                                 the request may",
                            )
                            .error()
                    }
                })
            })
    }

    /// Reads language-engine and server claims for the candidates each request selects, in
    /// `directions`, retaining every original row at its physical occurrence. Engine failures
    /// propagate through the shared read deadline.
    pub(in crate::server) async fn provider_claims(
        &self,
        resolved: &ResolvedWorkspace,
        requests: &[SymbolCandidatesParams],
        directions: &[TraversalDirection],
        end: tokio::time::Instant,
    ) -> Result<ProviderClaims, RiftError> {
        let mut claims = if directions.contains(&TraversalDirection::In) {
            self.retained_claims(resolved, requests).await?
        } else {
            ProviderClaims::default()
        };
        let engines = self.engine_pool_for(&resolved.published).await;
        let requests = requests
            .iter()
            .filter(|request| engines.engine_for(&request.fqdn.language()).is_some())
            .cloned()
            .collect::<Vec<_>>();
        if requests.is_empty() {
            return Ok(claims);
        }
        let mut languages = requests.iter().map(|request| request.fqdn.language());
        if languages.any(|language| engines.embedded_root(&language).is_some()) {
            self.python_files(resolved).await?;
        }
        // Outside an answer that starts over there is nothing to note it in.
        let _ = crate::server::ANSWER_READS.try_with(|reads| {
            reads
                .asked_engine
                .store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let reads = Arc::clone(&resolved.published.reads);
        let served = self
            .lanes
            .read
            .run("edge claim owners", move || {
                let mut owners = BTreeSet::new();
                for request in &requests {
                    let catalog = reads.workspace_index().symbol_candidates(request)?;
                    owners.extend(
                        catalog
                            .contributions()
                            .map(|member| member.identity().owner().clone()),
                    );
                }
                Ok(owners)
            })
            .await?;
        if served.is_empty() {
            return Ok(claims);
        }
        let reads = Arc::clone(&resolved.published.reads);
        let capture = Arc::clone(&engines);
        let roots = self
            .lanes
            .read
            .run("edge package roots", move || {
                Ok(rift_server::CalleeRoots::read(&reads, &capture))
            })
            .await?;
        let mut coverage = claims.coverage.clone();
        coverage.entry(EdgeProvider::Engine).or_insert(true);
        for fqdn in &served {
            for direction in directions {
                let answers = self
                    .direction_claims(resolved, (&engines, &roots), fqdn, *direction, end)
                    .await;
                for answer in answers {
                    let (complete, answer) = match answer {
                        Ok(answer) => answer,
                        Err(error)
                            if error.slug()
                                == rift_error::errors::lsp::engine_refused_terminal::SLUG =>
                        {
                            claims.refusals.insert(error.to_string());
                            admit(&mut coverage, false, &[]);
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    claims.refusals.extend(answer.refusals);
                    admit(&mut coverage, complete, &answer.rows);
                    claims.rows.extend(answer.rows);
                }
            }
        }
        claims.coverage = coverage;
        Ok(claims)
    }

    /// The original rows of each engine read of `fqdn` in `direction`, with whether that
    /// read covered it.
    async fn direction_claims(
        &self,
        resolved: &ResolvedWorkspace,
        (engines, roots): (&rift_server::EnginePool, &rift_server::CalleeRoots),
        fqdn: &SymbolAddress,
        direction: TraversalDirection,
        end: tokio::time::Instant,
    ) -> Vec<Result<(bool, ProviderClaims), RiftError>> {
        let reads = &resolved.published.reads;
        let mut answers = Vec::new();
        answers.push(match direction {
            TraversalDirection::Out => Box::pin(self.inventory_for_kind(
                resolved,
                EdgeKind::Calls,
                (fqdn, direction),
                None,
                end,
            ))
            .await
            .map(|inventory| inventory_rows(&inventory, EdgeKind::Calls, fqdn, direction)),
            TraversalDirection::In => Box::pin(rift_server::graph_calls(
                reads, engines, roots, fqdn, direction, end,
            ))
            .await
            .map(|calls| {
                (
                    calls.complete,
                    ProviderClaims {
                        rows: calls.edges,
                        ..ProviderClaims::default()
                    },
                )
            }),
        });
        answers.push(match direction {
            TraversalDirection::In => Box::pin(rift_server::graph_references(
                reads,
                engines,
                fqdn,
                false,
                rift_server::EngineWalkDeadline::AdmitBefore(end),
            ))
            .await
            .map(|references| {
                (
                    references.complete,
                    ProviderClaims {
                        rows: references.edges,
                        ..ProviderClaims::default()
                    },
                )
            }),
            TraversalDirection::Out => {
                let occurrences = rift_search::sparql::OccurrenceSelection {
                    source: false,
                    enclosing: true,
                };
                Box::pin(self.inventory_for_kind(
                    resolved,
                    EdgeKind::References,
                    (fqdn, direction),
                    Some(occurrences),
                    end,
                ))
                .await
                .map(|inventory| inventory_rows(&inventory, EdgeKind::References, fqdn, direction))
            }
        });
        match Box::pin(self.inventory_of_types(resolved, (fqdn, direction), end)).await {
            Ok(inventory) => answers.extend(
                INVENTORY_KINDS.map(|kind| Ok(inventory_rows(&inventory, kind, fqdn, direction))),
            ),
            Err(error) => answers.push(Err(error)),
        }
        answers
    }
}

/// The rows of `kind` an inventory holds for `fqdn` in `direction`, with its coverage.
fn inventory_rows(
    inventory: &super::InventoryRead,
    kind: EdgeKind,
    fqdn: &SymbolAddress,
    direction: TraversalDirection,
) -> (bool, ProviderClaims) {
    let calls = inventory
        .calls
        .get(fqdn)
        .filter(|_| kind == EdgeKind::Calls);
    let rows = inventory
        .edge_facts
        .iter()
        .chain(calls.into_iter().flat_map(|calls| &calls.edges))
        .filter(|edge| {
            edge.kinds.contains(&kind)
                && match direction {
                    TraversalDirection::Out => &edge.from == fqdn,
                    TraversalDirection::In => &edge.to == fqdn,
                }
        })
        .cloned()
        .collect();
    (
        !inventory.partial && calls.is_none_or(|calls| calls.complete),
        ProviderClaims {
            refusals: inventory
                .warnings
                .iter()
                .filter_map(|warning| match warning {
                    rift_protocol::read::ReadWarning::CapabilityUnavailable { detail } => {
                        Some(detail.clone())
                    }
                    _ => None,
                })
                .collect(),
            rows,
            ..ProviderClaims::default()
        },
    )
}

fn admit(coverage: &mut BTreeMap<EdgeProvider, bool>, complete: bool, rows: &[StoredEdge]) {
    for row in rows {
        coverage.entry(row.provider).or_insert(true);
    }
    for covered in coverage.values_mut() {
        *covered &= complete;
    }
}

/// Selects every candidate of a reached flow address.
pub(in crate::server::candidates) fn flow_request(
    address: SymbolAddress,
) -> SymbolCandidatesParams {
    SymbolCandidatesParams {
        fqdn: address,
        revision: None,
        source: None,
        binding: None,
        include: BTreeSet::new(),
        max_results: rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
        page: 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_protocol::mcp_flows::FlowsToolResult;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn engine_rounds_queue_only_unseen_neighbors_in_the_selected_direction() {
        use rift_provider::traversal::FlowBudget;
        let [a, b, c] = ["a", "b", "c"].map(|name| {
            SymbolAddress::parse(&format!("rift://symbol/rust/kit#{name}")).expect("address")
        });
        let edges = [(&a, &b), (&b, &c), (&b, &c), (&b, &b)];
        let seen = BTreeSet::from([b.clone()]);
        for (direction, expected) in [(TraversalDirection::Out, &c), (TraversalDirection::In, &a)] {
            let bytes = 4 * std::mem::size_of::<SymbolAddress>() + expected.as_str().len();
            let budget = FlowBudget::new(bytes, || false);
            let fresh = flow_neighbors(edges, direction, &seen, &budget).expect("one new address");
            assert_eq!(fresh, BTreeSet::from([expected.clone()]));
            let visited = seen.union(&fresh).cloned().collect();
            assert!(
                flow_neighbors(edges, direction, &visited, &budget)
                    .expect("no new addresses")
                    .is_empty()
            );
            assert!(matches!(
                flow_neighbors(edges, direction, &seen, &budget),
                Err(SymbolUnavailableReason::ResultBound)
            ));
        }
    }

    /// The steps of each flow from `main` to `leaf` under the settings `configuration` adds,
    /// and the walks made for engine inputs.
    async fn flows_under(configuration: &str) -> TestResult<(Vec<String>, usize)> {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), configuration)?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function leaf() { return 1; }\nexport function main() { return leaf(); }\n",
        )?;
        let limits = rift_index::WorkspaceIndexLimits::default();
        let server = RiftMcp::build_settled_unwatched(directory.path(), limits).await?;
        let params = serde_json::from_value(serde_json::json!({
            "from": "rift://symbol/typescript/index#main",
            "to": "rift://symbol/typescript/index#leaf",
        }))?;
        let walks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let read = Box::pin(server.read_flows(params));
        let answer = INPUT_WALKS.scope(Arc::clone(&walks), read).await?.0;
        let FlowsToolResult::Flows { flows, .. } = answer else {
            return Err(format!("both ends exist: {answer:#?}").into());
        };
        let flows = flows
            .iter()
            .map(|flow| {
                flow.steps
                    .iter()
                    .flat_map(|step| {
                        let kind = step.kind.as_ref().map(|kind| kind.0.as_str());
                        kind.into_iter().chain([step.symbol.as_str()])
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        Ok((flows, walks.load(std::sync::atomic::Ordering::Relaxed)))
    }

    /// The call reads the name it calls, so it is a flow of each kind.
    const MAIN_TO_LEAF: [&str; 2] = [
        "rift://symbol/typescript/index#main calls rift://symbol/typescript/index#leaf",
        "rift://symbol/typescript/index#main reads rift://symbol/typescript/index#leaf",
    ];

    #[tokio::test]
    async fn a_flow_without_an_engine_walks_for_no_engine_inputs() -> TestResult {
        let (flows, walks) = flows_under("").await?;
        assert_eq!(flows, MAIN_TO_LEAF);
        assert_eq!(walks, 0, "no engine can be asked");
        Ok(())
    }

    /// The engine serves a language the walk does not meet, so the read starts none.
    #[tokio::test]
    async fn a_flow_beside_an_engine_walks_for_its_inputs() -> TestResult {
        let engine = "[languages.rust.lsp]\ncommand = 'missing-engine'\n";
        let (flows, walks) = flows_under(engine).await?;
        assert_eq!(flows, MAIN_TO_LEAF);
        assert!(walks > 0, "an engine could serve an address on the way");
        Ok(())
    }
}
