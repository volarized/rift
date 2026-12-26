//! Standard library symbols that the project only uses, read from the global index.

use std::collections::BTreeSet;

use rift_protocol::identity::{
    SourceAddress, SourceNamespace, SourceTarget, SymbolAddress, SymbolAddressNamespace,
    SymbolNamespace,
};
use rift_protocol::mcp_symbol::{SymbolCandidateReads, SymbolsRequest};
use rift_protocol::read::Pagination;
use rift_protocol::symbol_read::{SymbolFqdns, SymbolSourceInclude};

use super::super::RiftMcp;
use super::super::graph_query::edges::targets::{absent_targets, accepted_targets};
use crate::global::answers::Known;
use crate::server::ResolvedWorkspace;

impl RiftMcp {
    /// Gives each address of `answer` that names a standard library symbol and has no
    /// candidate in the project the one candidate the global index holds at the release of
    /// the dependency context. An address stays as read when the global index is off, the
    /// release is no exact version, the request fails or passes `deadline`, or the answer
    /// is no single candidate of that release's runtime.
    #[allow(clippy::too_many_lines)]
    pub(super) async fn read_project_libraries(
        &self,
        resolved: &ResolvedWorkspace,
        params: &SymbolsRequest,
        answer: &mut SymbolCandidateReads,
        deadline: tokio::time::Instant,
    ) {
        let wanted = answer
            .symbols
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.candidates.is_empty())
            .filter_map(|(index, entry)| {
                let library = entry.library.as_ref()?;
                Some((index, entry.fqdn.clone(), library.name.clone()))
            })
            .collect::<Vec<_>>();
        if wanted.is_empty() {
            return;
        }
        let configuration = resolved.published.configuration.global_configuration();
        if !configuration.enabled {
            return;
        }
        let ttl = std::time::Duration::from_millis(configuration.failure_ttl.milliseconds());
        let context = resolved.published.reads.dependency_context();
        let mut groups = std::collections::BTreeMap::<_, Vec<(usize, SymbolAddress)>>::new();
        for (index, address, name) in wanted {
            let owner = SymbolAddressNamespace::Runtime { runtime: name };
            let Ok(Some(release)) = context.select_release(&owner, None) else {
                continue;
            };
            if release.release_version().is_some() {
                groups.entry(release).or_default().push((index, address));
            }
        }
        if groups.is_empty() {
            return;
        }
        let Ok((slot, generation)) = self.global.client_generation(&configuration).await else {
            return;
        };
        let Ok(client) = crate::global::served_client(&slot, context, &configuration.registries)
        else {
            return;
        };
        for (release, members) in groups {
            for batch in members.chunks(rift_protocol::symbol_read::SYMBOL_FQDNS_MAX) {
                let asked = batch
                    .iter()
                    .map(|(_, address)| address.clone())
                    .collect::<BTreeSet<_>>();
                let Ok(fqdn) = SymbolFqdns::new(asked.iter().cloned().collect()) else {
                    continue;
                };
                let documentation = params.include.contains(&SymbolSourceInclude::Documentation);
                let request = SymbolsRequest {
                    context: SymbolNamespace::Local,
                    fqdn,
                    revision: Some(release.clone()),
                    source: None,
                    binding: None,
                    include: documentation
                        .then_some(SymbolSourceInclude::Documentation)
                        .into_iter()
                        .collect(),
                    // The accepted candidate needs the whole list; the page asked for is cut
                    // from the accepted one below.
                    page: 1,
                    max_results: rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
                };
                let read = client
                    .answer_by(deadline, "symbols", client.symbols_with_evidence(&request))
                    .await;
                let held = match read {
                    Ok(held) => {
                        self.global.observe(crate::global::RouteState::Available);
                        held
                    }
                    Err(error) => {
                        self.global.observe(crate::global::failure_state(&error));
                        rift_tracing::debug!(component = "symbols", %error, "standard library request failed");
                        if tokio::time::Instant::now() >= deadline {
                            return;
                        }
                        continue;
                    }
                };
                let asked_release = (release.clone(), None);
                let absent = absent_targets(&held.value, &asked, &asked_release);
                let accepted = accepted_targets(held.value.clone(), &asked, &asked_release);
                rift_tracing::debug!(
                    component = "symbols",
                    asked = asked.len(),
                    accepted = accepted.len(),
                    "standard library symbols"
                );
                self.remember_standard_answers(
                    generation,
                    &asked_release,
                    &asked,
                    &accepted,
                    &absent,
                    ttl,
                );
                for target in accepted {
                    let Some(found) = held
                        .value
                        .symbols
                        .iter()
                        .find(|found| found.fqdn == target.asked)
                    else {
                        continue;
                    };
                    for (index, address) in batch {
                        if address == &target.asked {
                            let entry = &mut answer.symbols[*index];
                            let total = u64::try_from(found.candidates.len()).unwrap_or(u64::MAX);
                            let pagination =
                                Pagination::new(params.page, params.max_results.max(1), total);
                            entry.candidates = found
                                .candidates
                                .iter()
                                .skip(pagination.offset())
                                .take(usize::try_from(params.max_results).unwrap_or(usize::MAX))
                                .cloned()
                                .collect();
                            entry.pagination = pagination;
                            entry.library = None;
                            entry.closest.clear();
                        }
                    }
                }
            }
        }
    }
}

impl RiftMcp {
    /// The uses in the served project of `symbol`, a standard library symbol read from
    /// `near`. A use asked for the address the project wrote, which is not always the address
    /// that defines the symbol: the uses of every address the release accepted for it count.
    pub(super) async fn project_uses(
        &self,
        symbol: &SymbolAddress,
        near: &SourceAddress,
    ) -> Result<Vec<rift_server::ProjectUse>, crate::server::ToolFailure> {
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(
                super::super::wire::ErrorPhase::Read,
                deadline,
                crate::server::HistoryRead::Skipped,
            )
            .await?;
        let reads = std::sync::Arc::clone(&resolved.published.reads);
        let near = near.without_range();
        let mut addresses = self.global.with_standard_answers(|answers| {
            answers
                .accepted_values()
                .filter(|target| &target.id == symbol && target.source.without_range() == near)
                .map(|target| target.asked.clone())
                .collect::<Vec<_>>()
        });
        addresses.push(symbol.clone());
        self.lanes
            .read
            .run("project uses of a library symbol", move || {
                reads.project_uses_of(&addresses)
            })
            .await
            .map_err(super::read_failure)
    }

    /// The file and line of `symbol` in the release that `near`, a standard library source,
    /// belongs to: the declaration the global index holds at the release of the dependency
    /// context. Answers already accepted are not asked again; none when the global index is
    /// off, fails or passes the deadline, or does not define the symbol in that release.
    pub(super) async fn library_place(
        &self,
        near: &SourceAddress,
        symbol: &SymbolAddress,
    ) -> Option<(String, Option<u64>)> {
        let owner = SymbolAddressNamespace::Runtime {
            runtime: near
                .selector("runtime")
                .filter(|_| near.namespace() == SourceNamespace::Stdlib)?
                .to_owned(),
        };
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(
                super::super::wire::ErrorPhase::Read,
                deadline,
                crate::server::HistoryRead::Skipped,
            )
            .await
            .ok()?;
        let configuration = resolved.published.configuration.global_configuration();
        if !configuration.enabled {
            return None;
        }
        let context = resolved.published.reads.dependency_context();
        let release = context.select_release(&owner, None).ok()??;
        release.release_version()?;
        let (slot, generation) = self.global.client_generation(&configuration).await.ok()?;
        let asked_release = (release.clone(), None);
        let key = (symbol.clone(), release.clone(), None);
        let known = self.global.with_standard_answers(|answers| {
            answers.known(generation, &key, tokio::time::Instant::now())
        });
        let target = match known {
            Known::Accepted(target) => target,
            Known::Missing(_) => return None,
            Known::Unknown => {
                let asked = BTreeSet::from([symbol.clone()]);
                let request = SymbolsRequest {
                    context: SymbolNamespace::Local,
                    fqdn: SymbolFqdns::new(vec![symbol.clone()]).ok()?,
                    revision: Some(release.clone()),
                    source: None,
                    binding: None,
                    include: BTreeSet::new(),
                    page: 1,
                    max_results: rift_protocol::symbol_read::SYMBOL_MAX_RESULTS,
                };
                let client =
                    crate::global::served_client(&slot, context, &configuration.registries).ok()?;
                let read = client
                    .answer_by(
                        deadline.at(),
                        "symbols",
                        client.symbols_with_evidence(&request),
                    )
                    .await;
                let held = match read {
                    Ok(held) => {
                        self.global.observe(crate::global::RouteState::Available);
                        held
                    }
                    Err(error) => {
                        self.global.observe(crate::global::failure_state(&error));
                        return None;
                    }
                };
                let absent = absent_targets(&held.value, &asked, &asked_release);
                let accepted = accepted_targets(held.value, &asked, &asked_release);
                let ttl =
                    std::time::Duration::from_millis(configuration.failure_ttl.milliseconds());
                self.remember_standard_answers(
                    generation,
                    &asked_release,
                    &asked,
                    &accepted,
                    &absent,
                    ttl,
                );
                accepted.into_iter().next()?
            }
        };
        match target.source.target() {
            SourceTarget::Path(path) => Some((path.clone(), target.line)),
            _ => None,
        }
    }
}
