use std::sync::Arc;

mod edge_answer;
mod edges_of_source;
mod library;
mod remote_edges;
mod retained;
mod uses;

use super::RiftMcp;
use super::graph_query::edges::joined::EngineTargets;
use super::graph_query::edges::targets::{StandardTargets, TargetOwners};
use super::read_failure;
use crate::output::Json;
use rift_error::{RiftError, errors};
use rift_index::ProviderClaims;
use rift_protocol::identity::SymbolAddress;
use rift_protocol::identity::SymbolNamespace;
use rift_protocol::mcp_edges::{EdgesRequest, EdgesResult};
use rift_protocol::mcp_flows::{FLOWS_MAX_RESULTS, FlowEndpoint, FlowsToolParams, FlowsToolResult};
use rift_protocol::mcp_symbol::{SymbolCandidateReads, SymbolsRequest};
use rift_protocol::read::ReadWarning;
use rift_protocol::symbol_read::{SymbolReadErrorContext, SymbolUnavailableReason};

pub(super) mod release;

/// Only addresses published for a collision carry a namespace suffix.
fn rust_alternative(bare: &SymbolAddress, candidate: &SymbolAddress) -> bool {
    if bare.language().name != "rust" || bare.path().declarations().is_empty() {
        return false;
    }
    candidate
        .as_str()
        .strip_prefix(bare.as_str())
        .and_then(|tail| tail.strip_prefix('@'))
        .is_some_and(|suffix| {
            matches!(suffix, "field" | "value" | "type" | "variant" | "macro")
                || (suffix.starts_with("trait(") && suffix.ends_with(')') && !suffix.contains('/'))
        })
}

fn rust_namespace_probes(bare: &SymbolAddress) -> Vec<SymbolAddress> {
    let path = bare.path();
    if bare.language().name != "rust"
        || path
            .declarations()
            .last()
            .is_none_or(|name| name.contains('@'))
    {
        return Vec::new();
    }
    ["field", "value", "type", "variant", "macro"]
        .into_iter()
        .filter_map(|suffix| {
            let mut members = path.declarations().to_vec();
            let member = members.last_mut()?;
            member.push('@');
            member.push_str(suffix);
            bare.with_path(&path.with_declarations(members)).ok()
        })
        .collect()
}

/// What a snapshot of a commit holds of the documentation when symbols, their edges or their
/// flows are read from it: they show the text of the source files alone.
const SNAPSHOT_DOCUMENTATION: rift_index::SnapshotDocumentation =
    rift_index::SnapshotDocumentation::LeftOut;

/// What a read of symbols says of an address the project holds no symbol at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MissingSymbols {
    /// Nothing: the reader wants the symbols the project holds.
    Unexplained,
    /// Retains other places when analysis has no usable declarations for one symbol.
    Places,
    /// Its library, or the closest symbols of the project.
    Explained,
    /// As [`Self::Explained`], and the candidate the global index holds for an address of the
    /// standard library.
    WithLibraries,
}

impl MissingSymbols {
    /// Whether the answer says what an address without a candidate is.
    fn explains(self) -> bool {
        matches!(self, Self::Explained | Self::WithLibraries)
    }

    fn accept(
        self,
        fqdn: &SymbolAddress,
        read: Result<rift_protocol::symbol_read::SymbolCandidatesResult, RiftError>,
    ) -> Result<Option<rift_protocol::symbol_read::SymbolCandidatesResult>, RiftError> {
        match read {
            Ok(read) => Ok(Some(read)),
            Err(error)
                if self == Self::Places
                    && error.slug() == errors::server::read_no_results::SLUG =>
            {
                rift_tracing::warn!(
                    component = "mcp",
                    operation = "read.edges",
                    %fqdn,
                    %error,
                    "the places of a symbol that edges reach could not be read"
                );
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

impl RiftMcp {
    /// Reads selected candidates from one accepted workspace publication or released source.
    #[cfg(test)]
    pub(in crate::server) async fn read_symbols(
        &self,
        params: SymbolsRequest,
    ) -> Result<Json<SymbolCandidateReads>, super::ToolFailure> {
        self.read_symbols_with(params, MissingSymbols::Explained)
            .await
    }

    /// Reads the symbols the project holds among those `params` names, like
    /// [`Self::read_symbols_with`]. An address without one gets neither a library nor closest
    /// symbols, which take a pass over every symbol of the project.
    async fn read_held_symbols(
        &self,
        params: SymbolsRequest,
    ) -> Result<Json<SymbolCandidateReads>, super::ToolFailure> {
        self.read_symbols_with(params, MissingSymbols::Places).await
    }

    /// Reads symbols like [`Self::read_symbols_with`], and gives an address of the standard library
    /// that the project only uses the candidate the global index holds. Only the `symbols`
    /// tool asks; reads that place other symbols never wait on the global index.
    pub(in crate::server) async fn read_symbols_with_libraries(
        &self,
        params: SymbolsRequest,
    ) -> Result<Json<SymbolCandidateReads>, super::ToolFailure> {
        self.read_symbols_with(params, MissingSymbols::WithLibraries)
            .await
    }

    async fn read_symbols_with(
        &self,
        mut params: SymbolsRequest,
        missing: MissingSymbols,
    ) -> Result<Json<SymbolCandidateReads>, super::ToolFailure> {
        rift_protocol::symbol_read::check_page(params.page, params.max_results)
            .map_err(read_failure)?;
        self.under_one_deadline(Box::pin(async {
            let owner = release::selected_owner(&params.context, params.source.as_ref())
                .map_err(read_failure)?;
            if let Some(owner) = owner {
                return Box::pin(self.release_symbols(&owner, params)).await;
            }
            if params.revision.is_none() {
                params.revision = source_revision(params.source.as_ref()).map_err(read_failure)?;
            }
            let git = crate::server::git_files(params.revision.as_ref());
            let remote_source = params.source.as_ref().is_some_and(|source| {
                source.namespace() != rift_protocol::identity::SourceNamespace::Local
            });
            let answer = if let Some(selection) = git_state(params.source.as_ref(), git.as_ref()) {
                self.read_in_source_state(selection, move |reads, ended, _| {
                    candidate_read(
                        reads,
                        &params,
                        missing,
                        |_| ProviderClaims::default(),
                        ended,
                    )
                })
                .await?
            } else if let Some(git) = git.filter(|_| !remote_source) {
                self.read_at((git, SNAPSHOT_DOCUMENTATION), move |reads, ended, _| {
                    candidate_read(
                        reads,
                        &params,
                        missing,
                        |_| ProviderClaims::default(),
                        ended,
                    )
                })
                .await?
            } else {
                let deadline = self.request_deadline().await;
                let resolved = self
                    .published_workspace(
                        super::wire::ErrorPhase::Read,
                        deadline,
                        crate::server::StoreRead::symbols(&params),
                    )
                    .await?;
                if let Some(held) = self
                    .project_symbols_before_context(&resolved, &params, missing)
                    .await
                {
                    return Ok(held);
                }
                let resolved = self
                    .with_known_dependency_context(resolved, deadline)
                    .await?;
                self.symbols_in_publication(&resolved, params, missing)
                    .await?
            };
            Ok(answer)
        }))
        .await
    }

    /// The project can answer a misspelling in one of its own modules before the
    /// compiler reports its version. A missing library address still needs the context.
    async fn project_symbols_before_context(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        params: &SymbolsRequest,
        missing: MissingSymbols,
    ) -> Option<Json<SymbolCandidateReads>> {
        let project = params.context.is_local()
            && params.source.as_ref().is_none_or(|source| {
                source.namespace() == rift_protocol::identity::SourceNamespace::Local
            });
        let pending = resolved.published.reads.dependency_context_state()
            != rift_server::DependencyContextState::Known;
        if !project || !pending {
            return None;
        }
        let view = resolved
            .published
            .reads
            .workspace_index()
            .symbol_view()
            .ok()?;
        let local = missing.explains()
            && params
                .fqdn
                .iter()
                .all(|id| view.declares_module(id).unwrap_or(false));
        let mode = if local {
            MissingSymbols::Explained
        } else {
            MissingSymbols::Unexplained
        };
        let answer = self
            .symbols_in_publication(resolved, params.clone(), mode)
            .await
            .ok()?;
        let held = answer.0.symbols.iter().all(|entry| {
            entry.pagination.total > 0 || (local && !entry.undeclared && entry.library.is_none())
        });
        held.then_some(answer)
    }

    /// Reads the candidates of package or runtime symbols from the one release the request's
    /// source selects, after the workspace's registry defaults and dependency pins fill what
    /// the source leaves open.
    async fn release_symbols(
        &self,
        owner: &rift_protocol::identity::SymbolAddressNamespace,
        params: SymbolsRequest,
    ) -> Result<Json<SymbolCandidateReads>, super::ToolFailure> {
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(
                super::wire::ErrorPhase::Read,
                deadline,
                crate::server::StoreRead::Code,
            )
            .await?;
        let resolved = self
            .with_known_dependency_context(resolved, deadline)
            .await?;
        self.release_symbols_in(&resolved, owner, params).await
    }

    /// [`Self::release_symbols`] under the workspace publication the caller resolved.
    async fn release_symbols_in(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        owner: &rift_protocol::identity::SymbolAddressNamespace,
        mut params: SymbolsRequest,
    ) -> Result<Json<SymbolCandidateReads>, super::ToolFailure> {
        let (mut registry, mut revision) = params
            .source
            .as_ref()
            .map(|source| release::source_release(owner, source, params.revision.as_ref()))
            .transpose()
            .map_err(read_failure)?
            .unwrap_or_else(|| (None, params.revision.clone()));
        registry =
            release::select_registry(registry, params.context.registry()).map_err(read_failure)?;
        resolved
            .published
            .configuration
            .accepted_for_tool(super::wire::ErrorPhase::Read)?;
        let configuration = resolved.published.configuration.global_configuration();
        select_package_release(
            &configuration.registries,
            resolved.published.reads.dependency_context(),
            owner,
            &mut registry,
            &mut revision,
        )
        .map_err(read_failure)?;
        crate::global::served_release(
            resolved.published.reads.dependency_context(),
            owner,
            registry.as_ref(),
            revision.as_ref(),
            &configuration.registries,
        )
        .map_err(|_| unserved_target(owner))?;
        params.revision = Some(match revision {
            Some(revision) => revision,
            None => {
                return Err(unavailable_release(
                    &owner.namespace_iri().map_err(read_failure)?,
                ));
            }
        });
        self.symbols_in_publication(resolved, params, MissingSymbols::Explained)
            .await
    }

    /// Reads candidate owners through the same complete release pages as `symbols`, under the
    /// one publication `resolved` the search reads.
    pub(in crate::server::candidates) async fn graph_release_candidates(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        owner: &rift_protocol::identity::SymbolAddressNamespace,
        source: &rift_protocol::identity::SourceAddress,
        address: &rift_protocol::identity::SymbolAddress,
        requested: Option<&rift_protocol::revision::Revision>,
    ) -> Result<Vec<SymbolAddress>, super::ToolFailure> {
        let (registry, revision) =
            release::source_release(owner, source, requested).map_err(read_failure)?;
        let context = owner
            .with_registry(registry.as_ref())
            .map_err(read_failure)?;
        let params: SymbolsRequest = serde_json::from_value(serde_json::json!({
            "fqdn": address, "revision": revision, "context": context
        }))
        .map_err(|error| {
            read_failure(
                errors::server::read_invalid()
                    .field("fqdn")
                    .violation(error.to_string())
                    .error(),
            )
        })?;
        let Json(answer) = self.release_symbols_in(resolved, owner, params).await?;
        Ok(answer
            .symbols
            .into_iter()
            .flat_map(|entry| {
                entry
                    .candidates
                    .into_iter()
                    .map(|candidate| candidate.symbol.fqdn)
            })
            .collect())
    }

    async fn symbols_in_publication(
        &self,
        resolved: &super::super::ResolvedWorkspace,
        params: SymbolsRequest,
        missing: MissingSymbols,
    ) -> Result<Json<SymbolCandidateReads>, super::ToolFailure> {
        let remote = !params.context.is_local()
            || params.source.as_ref().is_some_and(|source| {
                source.namespace() != rift_protocol::identity::SourceNamespace::Local
            });
        if remote {
            match self.indexed_symbols(resolved, &params).await {
                Ok(Some(mut answer)) => {
                    if answer
                        .symbols
                        .iter()
                        .any(|entry| entry.pagination.total == 0)
                        && let Some(held) = self.kept_symbols(resolved, &params).await
                    {
                        fill_kept_symbols(&mut answer, &held);
                    }
                    return Ok(Json(answer));
                }
                Ok(None) => {
                    return Err(read_failure(
                        errors::server::read_unavailable()
                            .operation("symbols")
                            .detail(
                                "ambiguous Rust address requires a namespace or trait qualifier",
                            )
                            .error(),
                    ));
                }
                Err(error) => {
                    if let Some(held) = self.kept_symbols(resolved, &params).await
                        && held
                            .symbols
                            .iter()
                            .all(|entry| entry.pagination.total > 0 || entry.undeclared)
                    {
                        return Ok(Json(held));
                    }
                    return Err(error);
                }
            }
        }
        let mut answer = self
            .awaited_tree_read(resolved, {
                let params = params.clone();
                let targets = resolved.published.engine_inventory.targets.clone();
                let checks = super::graph_query::edges::retained::EngineTargetReads::checks();
                move |reads, ended| {
                    candidate_read(
                        reads,
                        &params,
                        missing,
                        |requests| targets.select(requests).current(&checks).claims(),
                        ended,
                    )
                }
            })
            .await?;
        if missing == MissingSymbols::WithLibraries {
            let deadline = self.request_deadline().await;
            self.read_project_libraries(resolved, &params, &mut answer.0, deadline.at())
                .await;
        }
        if answer
            .0
            .symbols
            .iter()
            .any(|entry| entry.pagination.total == 0)
            && let Some(held) = self.kept_symbols(resolved, &params).await
        {
            fill_kept_symbols(&mut answer.0, &held);
        }
        Ok(answer)
    }

    /// A missing bare Rust address with qualified alternatives is ambiguous.
    /// Return Ok(None) so retained records cannot hide that ambiguity.
    async fn indexed_symbols(
        &self,
        resolved: &crate::server::ResolvedWorkspace,
        params: &SymbolsRequest,
    ) -> Result<Option<SymbolCandidateReads>, super::ToolFailure> {
        let configuration = resolved.published.configuration.global_configuration();
        let slot = self
            .global
            .client(&configuration)
            .await
            .map_err(read_failure)?;
        let client = crate::global::served_client(
            &slot,
            resolved.published.reads.dependency_context(),
            &configuration.registries,
        )
        .map_err(read_failure)?;
        let deadline = self.request_deadline().await;
        let answer = within_deadline(
            &client,
            deadline,
            "symbols",
            client.symbols_with_evidence(params),
        )
        .await?;
        if matches!(params.context, SymbolNamespace::Package { .. })
            && params.source.is_none()
            && params.binding.is_none()
            && params.page == 1
        {
            let mut probes = std::collections::BTreeSet::new();
            for entry in answer
                .value
                .symbols
                .iter()
                .filter(|entry| entry.candidates.is_empty())
            {
                if entry
                    .closest
                    .iter()
                    .any(|other| rust_alternative(&entry.fqdn, other))
                {
                    return Ok(None);
                }
                probes.extend(rust_namespace_probes(&entry.fqdn));
            }
            let probes = probes.into_iter().collect::<Vec<_>>();
            for group in probes.chunks(rift_protocol::symbol_read::SYMBOL_FQDNS_MAX) {
                let mut lookup = params.clone();
                lookup.fqdn = rift_protocol::symbol_read::SymbolFqdns::new(group.to_vec())
                    .expect("bounded distinct alternatives");
                lookup.include.clear();
                lookup.max_results = 1;
                let alternatives = within_deadline(
                    &client,
                    deadline,
                    "symbols",
                    client.symbols_with_evidence(&lookup),
                )
                .await?;
                if alternatives
                    .value
                    .symbols
                    .iter()
                    .any(|row| row.candidates.iter().any(|c| c.symbol.fqdn == row.fqdn))
                {
                    return Ok(None);
                }
            }
        }
        Ok(Some(answer.value))
    }

    /// Reads edges as [`Self::read_edges_held`] does, without the evidence.
    #[cfg(test)]
    pub(in crate::server) async fn read_edges(
        &self,
        params: EdgesRequest,
    ) -> Result<Json<EdgesResult>, super::ToolFailure> {
        self.under_one_deadline(Box::pin(async {
            let answer = self.read_edges_held(params, &mut None).await?;
            retained::remember_raw(&answer.0);
            Ok(answer)
        }))
        .await
    }

    /// Reads the edges of each selected candidate from its accepted publication: all of them
    /// at once in the project, a page of a release. A read of the current tree leaves its
    /// evidence in `held`.
    async fn read_edges_held(
        &self,
        params: EdgesRequest,
        held: &mut Option<EdgeEvidence>,
    ) -> Result<Json<EdgesResult>, super::ToolFailure> {
        self.under_one_deadline(Box::pin(async {
            let deadline = self.request_deadline().await;
            EdgeCut::Answer
                .read_by(
                    deadline,
                    Box::pin(self.read_edges_cut(params, held, EdgeCut::Answer)),
                )
                .await?
        }))
        .await
    }

    /// Reads edges as [`Self::read_edges_held`] does, as many as `cut` says. A release answers
    /// in pages either way.
    async fn read_edges_cut(
        &self,
        mut params: EdgesRequest,
        held: &mut Option<EdgeEvidence>,
        cut: EdgeCut,
    ) -> Result<Json<EdgesResult>, super::ToolFailure> {
        rift_protocol::symbol_read::check_page(params.page, params.max_results)
            .map_err(read_failure)?;
        self.under_one_deadline(Box::pin(async {
            if params.revision.is_none() {
                params.revision = source_revision(params.source.as_ref()).map_err(read_failure)?;
            }
            let git = crate::server::git_files(params.revision.as_ref());
            let remote = params.source.as_ref().is_some_and(|source| {
                source.namespace() != rift_protocol::identity::SourceNamespace::Local
            });
            let remote = remote
                || params
                    .revision
                    .as_ref()
                    .is_some_and(|revision| revision.release_version().is_some());
            if let Some(selection) = git_state(params.source.as_ref(), git.as_ref()) {
                return self.edges_in_state(selection, params, cut).await;
            }
            if let Some(git) = git.filter(|_| !remote) {
                return self.edges_in_state(git, params, cut).await;
            }
            let deadline = self.request_deadline().await;
            let resolved = self
                .published_workspace(
                    super::wire::ErrorPhase::Read,
                    deadline,
                    crate::server::StoreRead::Code,
                )
                .await?;
            // The edges attached to a local symbol need package discovery only
            // when the publication identifies an outside owner below.
            let outgoing = params
                .directions()
                .contains(&rift_protocol::read::TraversalDirection::Out);
            let resolved = if remote || (outgoing && matches!(cut, EdgeCut::Answer)) {
                self.with_known_dependency_context(resolved, deadline)
                    .await?
            } else {
                resolved
            };
            if remote {
                return self
                    .remote_edges_with_kept(resolved, params, cut, deadline)
                    .await;
            }
            let evidence = self.edge_evidence(resolved, &params, cut, deadline).await?;
            let evidence = held.insert(evidence);
            let Json(mut answer) = self
                .evident_edges(evidence, params.clone(), cut, deadline)
                .await?;
            self.declare_kept(&evidence.resolved, &params, &mut answer)
                .await;
            Ok(Json(answer))
        }))
        .await
    }

    /// Reads Git-state edges from the shared preparation of commits, staged files and child
    /// checkouts, which sources and change use too. Only the edge walk belongs to the request.
    async fn edges_in_state(
        &self,
        selection: rift_server::SourceStateSelection,
        params: EdgesRequest,
        cut: EdgeCut,
    ) -> Result<Json<EdgesResult>, super::ToolFailure> {
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_for_answer(
                super::wire::ErrorPhase::Read,
                deadline,
                crate::server::StoreRead::Unread,
            )
            .await?;
        let answer = crate::server::SOURCE_STATE.try_with(Arc::clone).ok();
        let mut held = match &answer {
            Some(answer) => Some(answer.lock().await),
            None => None,
        };
        if let Some(state) = held
            .as_deref()
            .and_then(|state| state.as_ref())
            .filter(|state| {
                state.root == self.root
                    && state.selection == selection
                    && state.snapshot.documentation.serves(SNAPSHOT_DOCUMENTATION)
            })
        {
            let reads = self.snapshot_reads(&state.snapshot).await?;
            drop(held);
            return self.read_state_edges(reads, params, cut).await;
        }
        let requested = selection.clone();
        let snapshot = self.edge_state_snapshot(&resolved, selection).await?;
        let reads = self.snapshot_reads(&snapshot).await?;
        if let Some(held) = held.as_mut() {
            **held = Some(crate::server::HeldSourceState {
                root: self.root.clone(),
                selection: requested,
                snapshot,
            });
        }
        drop(held);
        self.read_state_edges(reads, params, cut).await
    }

    async fn read_state_edges(
        &self,
        reads: Arc<rift_server::ReadService>,
        params: EdgesRequest,
        cut: EdgeCut,
    ) -> Result<Json<EdgesResult>, super::ToolFailure> {
        self.lanes
            .read
            .run_while_awaited("revision edges", move |token| {
                edge_read(&reads, &params, cut, &|| token.is_cancelled())
            })
            .await
            .map(Json)
            .map_err(read_failure)
    }

    /// Registers source-state preparation before its worker starts, so every selection
    /// can finish after the question's deadline and serve its next question.
    async fn edge_state_snapshot(
        &self,
        resolved: &crate::server::ResolvedWorkspace,
        selection: rift_server::SourceStateSelection,
    ) -> Result<Arc<crate::server::CommitSnapshot>, super::ToolFailure> {
        self.revision_read(&resolved.published)?;
        let (selection, source_key) = self.edge_selection_key(selection).await?;
        let snapshot = crate::server::CommitSnapshot {
            selection,
            source_key,
            policy: self
                .validation
                .commit_policy
                .load(std::sync::atomic::Ordering::SeqCst),
            configuration: resolved.published.configuration.file_state.clone(),
            documentation: SNAPSHOT_DOCUMENTATION,
            memory_probe: None,
            reads: std::sync::OnceLock::new(),
            changed: tokio::sync::Notify::new(),
            files: Arc::default(),
            build: std::sync::Mutex::new(None),
            started: std::sync::atomic::AtomicBool::new(false),
        };
        self.commit_snapshots.shared(self, resolved, snapshot)
    }

    async fn edge_selection_key(
        &self,
        mut selection: rift_server::SourceStateSelection,
    ) -> Result<
        (
            rift_server::SourceStateSelection,
            crate::server::commit_reads::SourceStateKey,
        ),
        super::ToolFailure,
    > {
        let root = self.root.clone();
        self.lanes
            .read
            .run_while_awaited("edge revision", move |_| {
                if let Some(revision) = selection.revision.take() {
                    selection.revision =
                        Some(rift_server::ReadService::commit_of(&root, &revision)?);
                }
                let key = crate::server::commit_reads::source_key(&root, &selection);
                Ok((selection, key))
            })
            .await
            .map_err(read_failure)
    }

    /// Builds the evidence a read of the local edges `params` and `cut` name serves: the
    /// publication of each symbol once, with what the same records show of its outside targets.
    async fn edge_evidence(
        &self,
        resolved: crate::server::ResolvedWorkspace,
        params: &EdgesRequest,
        cut: EdgeCut,
        deadline: crate::server::RequestDeadline,
    ) -> Result<EdgeEvidence, super::ToolFailure> {
        let requests = params
            .fqdn
            .iter()
            .map(|fqdn| params.candidate(fqdn))
            .collect::<Vec<_>>();
        let mut warnings = resolved
            .published
            .reads
            .require_syntax_of_any(&requests)
            .map_err(read_failure)?;
        let claims = match cut {
            EdgeCut::Answer => cut
                .read_by(
                    deadline,
                    Box::pin(self.provider_claims(
                        &resolved,
                        &requests,
                        &params.directions(),
                        deadline.at(),
                    )),
                )
                .await?
                .map_err(read_failure)?,
            EdgeCut::Every => ProviderClaims::default(),
        };
        resolved
            .published
            .configuration
            .accepted_for_tool(super::wire::ErrorPhase::Read)?;
        let reads = Arc::clone(&resolved.published.reads);
        let (directions, revision) = (params.directions(), params.revision.clone());
        warnings.extend(
            claims
                .refusals
                .iter()
                .cloned()
                .map(|detail| ReadWarning::CapabilityUnavailable { detail }),
        );
        let written = self.written_names(&requests);
        let index = reads.workspace_index_handle();
        let read = move |awaited: &tokio_util::sync::CancellationToken| {
            let cancelled = || awaited.is_cancelled();
            let revision = revision.as_ref();
            let symbols = edge_publications(
                &reads,
                requests,
                &directions,
                revision,
                (&claims, &written),
                &cancelled,
            )?;
            let (owners, engine) = edge_targets(&reads, &symbols, &written);
            Ok((symbols, owners, engine))
        };
        let publications = async {
            let lane = &self.lanes.read;
            if index.uses_prepared() {
                lane.run_large_while_awaited("edge publications", read)
                    .await
            } else {
                lane.run_prepared_while_awaited(
                    "edge publications",
                    crate::blocking::shared_uses(index, self.validation.cancellation.clone()),
                    read,
                )
                .await
            }
        };
        let (symbols, owners, engine) = cut
            .read_by(deadline, Box::pin(publications))
            .await?
            .map_err(read_failure)?;
        let resolved = if owners.is_empty() {
            resolved
        } else {
            self.with_known_dependency_context(resolved, deadline)
                .await?
        };
        #[cfg(test)]
        let _ = PUBLICATIONS
            .try_with(|built| built.fetch_add(symbols.len(), std::sync::atomic::Ordering::Relaxed));
        let (symbols, standard) = self
            .join_edge_targets(&resolved, symbols, (owners, engine), cut, deadline)
            .await?;
        Ok(EdgeEvidence {
            warnings,
            resolved,
            symbols: Arc::new(symbols),
            standard,
        })
    }

    async fn join_edge_targets(
        &self,
        resolved: &crate::server::ResolvedWorkspace,
        symbols: Vec<SymbolPublication>,
        (owners, engine): (TargetOwners, EngineTargets),
        cut: EdgeCut,
        deadline: crate::server::RequestDeadline,
    ) -> Result<(Vec<SymbolPublication>, StandardTargets), super::ToolFailure> {
        let standard = if owners.is_empty() {
            StandardTargets::default()
        } else {
            self.standard_targets_of_uses(
                resolved,
                edge_records(&symbols),
                &owners,
                deadline.graph_walk_end(resolved.capture_elapsed),
            )
            .await
            .joined_with(
                &engine,
                edge_records(&symbols),
                &owners,
                resolved.published.reads.dependency_context(),
            )
        };
        let symbols = if standard.joins_none() {
            symbols
        } else {
            let joined = standard.clone();
            let lane = &self.lanes.read;
            let targets = lane.run_while_awaited("edge targets", move |token| {
                join_targets(symbols, &joined, &|| token.is_cancelled())
            });
            cut.read_by(deadline, Box::pin(targets))
                .await?
                .map_err(read_failure)?
        };
        Ok((symbols, standard))
    }

    /// The names the project writes for each address of `requests` that declares a library
    /// symbol, as far as the global index has told: `std` names many symbols of `alloc`.
    fn written_names(
        &self,
        requests: &[rift_protocol::symbol_read::SymbolCandidatesParams],
    ) -> WrittenNames {
        self.global.with_standard_answers(|answers| {
            let mut written = WrittenNames::new();
            for target in answers.accepted_values() {
                if target.asked != target.id
                    && requests.iter().any(|request| request.fqdn == target.id)
                {
                    let names = written.entry(target.id.clone()).or_default();
                    names.push(target.asked.clone());
                }
            }
            written
        })
    }

    /// Reads the edges `params` and `cut` name from `evidence`, an answer of `edges` until
    /// `deadline`.
    async fn evident_edges(
        &self,
        evidence: &EdgeEvidence,
        params: EdgesRequest,
        cut: EdgeCut,
        deadline: crate::server::RequestDeadline,
    ) -> Result<Json<EdgesResult>, super::ToolFailure> {
        #[cfg(test)]
        let _ =
            PROJECTIONS.try_with(|read| read.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let symbols = Arc::clone(&evidence.symbols);
        let standard = evidence.standard.clone();
        let pages = self.awaited_tree_read(&evidence.resolved, move |reads, awaited| {
            let cancelled = || awaited.is_cancelled();
            edge_pages(reads, &params, &symbols, &standard, cut, &cancelled)
        });
        let mut result = cut.read_by(deadline, Box::pin(pages)).await??;
        result.0.warnings.extend(evidence.warnings.iter().cloned());
        Ok(result)
    }

    /// The engine claims and accepted outside targets a flows read walks.
    pub(super) async fn flow_evidence(
        &self,
        resolved: &crate::server::ResolvedWorkspace,
        params: &FlowsToolParams,
        deadline: crate::server::RequestDeadline,
        open: Option<rift_protocol::read::TraversalDirection>,
        budget: rift_provider::traversal::FlowBudget,
    ) -> Result<(ProviderClaims, StandardTargets), RiftError> {
        let reads = &resolved.published.reads;
        reads.require_endpoint_syntax(&params.from)?;
        reads.require_endpoint_syntax(&params.to)?;
        let claims = self
            .flow_provider_claims(
                resolved,
                params,
                deadline,
                open.unwrap_or(rift_protocol::read::TraversalDirection::Out),
                budget.clone(),
            )
            .await?;
        let standard = self
            .standard_targets_of_flows(
                resolved,
                params,
                &claims,
                deadline.graph_walk_end(resolved.capture_elapsed),
                open,
                budget,
            )
            .await?;
        Ok((claims, standard))
    }

    /// Reads paths between selected endpoints from local claims or their selected global owner.
    pub(in crate::server) async fn read_flows(
        &self,
        params: FlowsToolParams,
    ) -> Result<Json<FlowsToolResult>, super::ToolFailure> {
        params.context.validate().map_err(read_failure)?;
        release::validate_flow_registries(&params).map_err(read_failure)?;
        if params.max_results > FLOWS_MAX_RESULTS {
            return Err(read_failure(
                errors::server::read_limit_exceeded()
                    .field("max_results")
                    .limit(FLOWS_MAX_RESULTS)
                    .observed(params.max_results)
                    .error(),
            ));
        }
        if params.max_results == 0 {
            return Err(read_failure(
                errors::server::read_invalid()
                    .field("max_results")
                    .violation(format!("a flows read lists 1 to {FLOWS_MAX_RESULTS} flows"))
                    .error(),
            ));
        }
        rift_protocol::mcp_flows::accept_flows_page(params.page, params.max_results)
            .map_err(read_failure)?;
        self.answered_from_one_tree("flows", || {
            Box::pin(async {
                let answer = self.flows_over_one_publication(params.clone()).await?;
                retained::remember_flows(&answer.0);
                Ok(answer)
            })
        })
        .await
    }

    /// The body of [`Self::read_flows`], for parameters it accepted.
    async fn flows_over_one_publication(
        &self,
        mut params: FlowsToolParams,
    ) -> Result<Json<FlowsToolResult>, super::ToolFailure> {
        self.under_one_deadline(Box::pin(async {
            if !params.context.is_local()
                || [&params.from, &params.to].iter().any(|endpoint| {
                    endpoint.source().is_some_and(|source| {
                        source.namespace() != rift_protocol::identity::SourceNamespace::Local
                    })
                })
            {
                return self.nonlocal_flows(params).await;
            }
            if params.revision.is_none() {
                let from = source_revision(params.from.source()).map_err(read_failure)?;
                let to = source_revision(params.to.source()).map_err(read_failure)?;
                params.revision = from.or(to);
            }
            let git = crate::server::git_files(params.revision.as_ref());
            if let Some(git) = git {
                return self
                    .read_at((git, SNAPSHOT_DOCUMENTATION), move |reads, _, deadline| {
                        let ends_at = deadline.walk_end(std::time::Duration::ZERO).into_std();
                        flow_read_of_files(reads, &params, ends_at)
                    })
                    .await;
            }
            let deadline = self.request_deadline().await;
            let resolved = self
                .published_workspace(
                    super::wire::ErrorPhase::Read,
                    deadline,
                    crate::server::StoreRead::Code,
                )
                .await?;
            let resolved = self
                .with_known_dependency_context(resolved, deadline)
                .await?;
            let (claims, standard) = self
                .flow_evidence(
                    &resolved,
                    &params,
                    deadline,
                    None,
                    rift_provider::traversal::FlowBudget::default(),
                )
                .await
                .map_err(read_failure)?;
            let ends_at = deadline.walk_end(resolved.capture_elapsed).into_std();
            self.current_tree_read(&resolved, move |reads| {
                flow_read(reads, &params, &claims, &standard, ends_at)
            })
            .await
        }))
        .await
    }

    async fn nonlocal_flows(
        &self,
        params: FlowsToolParams,
    ) -> Result<Json<FlowsToolResult>, super::ToolFailure> {
        let deadline = self.request_deadline().await;
        let resolved = self
            .published_workspace(
                super::wire::ErrorPhase::Read,
                deadline,
                crate::server::StoreRead::Code,
            )
            .await?;
        let resolved = self
            .with_known_dependency_context(resolved, deadline)
            .await?;
        if self.retained_flow_selection(&resolved, &params).await? {
            let (claims, standard) = self
                .flow_evidence(
                    &resolved,
                    &params,
                    deadline,
                    None,
                    rift_provider::traversal::FlowBudget::default(),
                )
                .await
                .map_err(read_failure)?;
            let ends_at = deadline.walk_end(resolved.capture_elapsed).into_std();
            return self
                .current_tree_read(&resolved, move |reads| {
                    flow_read(reads, &params, &claims, &standard, ends_at)
                })
                .await;
        }
        resolved
            .published
            .configuration
            .accepted_for_tool(super::wire::ErrorPhase::Read)?;
        let configuration = resolved.published.configuration.global_configuration();
        let dependencies = resolved.published.reads.dependency_context();
        release::served_flow(&params, dependencies, &configuration.registries)?;
        let client = self
            .global
            .client(&configuration)
            .await
            .map_err(read_failure)?;
        let client = crate::global::served_client(
            &client,
            resolved.published.reads.dependency_context(),
            &configuration.registries,
        )
        .map_err(read_failure)?;
        let mut answer = within_deadline(&client, deadline, "flows", client.flows(&params)).await?;
        answer.echo(&params);
        finish_flow(answer, params.revision.as_ref())
            .map(Json)
            .map_err(read_failure)
    }
}

fn fill_kept_symbols(answer: &mut SymbolCandidateReads, held: &SymbolCandidateReads) {
    for entry in &mut answer.symbols {
        if entry.pagination.total == 0
            && entry.unreadable.is_none()
            && let Some(kept) = held.symbols.iter().find(|held| {
                held.fqdn == entry.fqdn && (held.pagination.total > 0 || held.undeclared)
            })
        {
            *entry = kept.clone();
        }
    }
}

fn select_package_release(
    defaults: &rift_protocol::configuration::RegistryConfiguration,
    context: &rift_dependency::DependencyContext,
    owner: &rift_protocol::identity::SymbolAddressNamespace,
    registry: &mut Option<rift_protocol::identity::Registry>,
    revision: &mut Option<rift_protocol::revision::Revision>,
) -> Result<(), RiftError> {
    rift_server::require_runtime_version(context, owner)?;
    if let SymbolNamespace::Package { manager, .. } = owner
        && registry.is_none()
    {
        *registry = defaults.for_manager(manager);
    }
    let selected = context
        .select_release_origin(owner, registry.as_ref(), revision.as_ref())
        .map_err(|reason| {
            if reason == rift_protocol::context::SelectionUnavailable::Conflicting {
                return errors::server::read_invalid()
                    .field(if revision.is_some() {
                        "revision"
                    } else {
                        "registry"
                    })
                    .violation("the requested selection conflicts with the dependency context")
                    .error();
            }
            let release = match revision.as_ref() {
                Some(revision) => revision.to_string(),
                None => match owner.namespace_iri() {
                    Ok(release) => release,
                    Err(error) => return error,
                },
            };
            reason.reason().read_error(
                "select release",
                &SymbolReadErrorContext {
                    release,
                    ..SymbolReadErrorContext::new("dependency context release selection")
                },
            )
        })?;
    if let Some((selected, origin)) = selected {
        *revision = Some(selected);
        *registry = origin;
    }
    Ok(())
}

/// Awaits one read of `client` within the request's remaining time, refusing
/// `read_unavailable` naming `operation` once that time is spent.
async fn within_deadline<T>(
    client: &rift_cloud_client::GlobalClient,
    deadline: crate::server::RequestDeadline,
    operation: &'static str,
    read: impl Future<Output = Result<T, RiftError>>,
) -> Result<T, super::ToolFailure> {
    client
        .answer_by(deadline.at(), operation, read)
        .await
        .map_err(|error| {
            if deadline.is_spent() {
                let step = crate::server::GLOBAL_READ_STEP;
                crate::server::deadline_failure(operation, step, deadline)
            } else {
                read_failure(error)
            }
        })
}

fn source_revision(
    source: Option<&rift_protocol::identity::SourceAddress>,
) -> Result<Option<rift_protocol::revision::Revision>, RiftError> {
    source
        .filter(|source| source.namespace() == rift_protocol::identity::SourceNamespace::Local)
        .and_then(|source| source.selector("revision"))
        .map(rift_protocol::revision::Revision::parse)
        .transpose()
}

/// Whether a read of `source` at `revision` answers from files of the project: the live ones,
/// those of a commit, or the staged ones.
fn reads_project_files(
    revision: Option<&rift_protocol::revision::Revision>,
    source: &rift_protocol::identity::SourceAddress,
) -> bool {
    source.namespace() == rift_protocol::identity::SourceNamespace::Local
        && revision.is_none_or(|revision| revision.release_version().is_none())
}

/// Normalizes the local source selector of one candidate request to this connection's
/// context. A source pinned to another revision than the one served is a selection failure.
fn select_source(
    reads: &rift_server::ReadService,
    served: &rift_protocol::revision::Revision,
    revision: Option<&rift_protocol::revision::Revision>,
    mut request: rift_protocol::symbol_read::SymbolCandidatesParams,
) -> Result<
    Result<rift_protocol::symbol_read::SymbolCandidatesParams, SymbolUnavailableReason>,
    RiftError,
> {
    let Some(source) = request.source.as_ref() else {
        return Ok(Ok(request));
    };
    match select_local_source(reads, served, revision, source)? {
        Ok(selected) => request.source = Some(selected),
        Err(reason) => return Ok(Err(reason)),
    }
    Ok(Ok(request))
}

/// Normalizes one local source selector to this connection's context. Other namespaces pass
/// unchanged. A source pinned to another revision than the one served is a selection failure.
fn select_local_source(
    reads: &rift_server::ReadService,
    served: &rift_protocol::revision::Revision,
    revision: Option<&rift_protocol::revision::Revision>,
    source: &rift_protocol::identity::SourceAddress,
) -> Result<Result<rift_protocol::identity::SourceAddress, SymbolUnavailableReason>, RiftError> {
    use rift_protocol::{
        identity::{SourceAddress, SourceNamespace},
        revision::RevisionPoint,
    };
    if source.namespace() != SourceNamespace::Local {
        return Ok(Ok(source.clone()));
    }
    let selected = source_revision(Some(source))?;
    if selected.is_some() && selected.as_ref() != revision && selected.as_ref() != Some(served) {
        let agrees = selected
            .as_ref()
            .and_then(rift_protocol::revision::Revision::git_revision)
            .and_then(|revision| {
                rift_history::Repository::open(reads.workspace_index().root())
                    .ok()?
                    .resolve(&revision.0)
                    .ok()
            })
            .is_some_and(|resolved| matches!(served.point(), RevisionPoint::Commit(commit) if commit == resolved.commit_id()));
        if !agrees {
            return Ok(Err(SymbolUnavailableReason::Selection));
        }
    }
    let mut normalized = SourceAddress::builder(SourceNamespace::Local, source.target().clone());
    for key in ["project", "worktree", "submodule", "cached", "profile"] {
        if let Some(value) = source.selector(key) {
            let value =
                if key == "worktree" && reads.workspace_index().root().to_str() == Some(value) {
                    "local"
                } else {
                    value
                };
            normalized = normalized.selector(key, value);
        }
    }
    if selected.is_some()
        && let RevisionPoint::Commit(commit) = served.point()
    {
        normalized = normalized.selector("revision", commit);
    }
    if let Some(range) = source.range() {
        normalized = normalized.range(range.clone());
    }
    Ok(Ok(normalized.build()?))
}

/// The Git state a local source's `cached` or `submodule` selector names, in the files
/// `git` the request selects. `None` when the source names neither, so the current tree
/// or those files alone serve the read.
fn git_state(
    source: Option<&rift_protocol::identity::SourceAddress>,
    git: Option<&rift_server::SourceStateSelection>,
) -> Option<rift_server::SourceStateSelection> {
    let source = source
        .filter(|source| source.namespace() == rift_protocol::identity::SourceNamespace::Local)?;
    let selected = source.selector("cached").is_some();
    let cached = selected || git.is_some_and(|git| git.cached);
    let submodule = source.selector("submodule").map(str::to_owned);
    (selected || submodule.is_some()).then(|| rift_server::SourceStateSelection {
        revision: git.filter(|_| !cached).and_then(|git| git.revision.clone()),
        cached,
        submodule,
    })
}

fn candidate_read(
    reads: &rift_server::ReadService,
    params: &SymbolsRequest,
    missing: MissingSymbols,
    retained: impl FnOnce(&[rift_protocol::symbol_read::SymbolCandidatesParams]) -> ProviderClaims,
    ended: &tokio_util::sync::CancellationToken,
) -> Result<SymbolCandidateReads, RiftError> {
    let (served, context) = (reads.served_revision()?, reads.local_context()?);
    let requests = params.fqdn.iter().map(|fqdn| params.candidate(fqdn));
    let requests = requests.collect::<Vec<_>>();
    let mut warnings = reads.require_syntax_of_any(&requests)?;
    let mut symbols = params
        .fqdn
        .iter()
        .zip(&requests)
        .map(|(fqdn, request)| {
            if ended.is_cancelled() {
                return errors::server::read_cancelled().fail();
            }
            let read =
                match select_source(reads, &served, params.revision.as_ref(), request.clone())? {
                    Ok(request) => reads.held_symbol_candidates(&request, &context),
                    Err(reason) => {
                        Err(reason.read_error("symbols", &SymbolReadErrorContext::symbol(request)))
                    }
                };
            missing.accept(fqdn, read)
        })
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>, RiftError>>()?;
    if missing.explains() {
        let cancelled = || ended.is_cancelled();
        if params.source.is_none() && params.binding.is_none() {
            let requests = requests
                .into_iter()
                .zip(&symbols)
                .filter_map(|(request, entry)| (entry.pagination.total == 0).then_some(request))
                .collect::<Vec<_>>();
            if !requests.is_empty() {
                uses::explain(
                    reads,
                    params,
                    &mut symbols,
                    &retained(&requests),
                    &cancelled,
                )?;
            }
        }
        reads.explain_missing_cancellable(&mut symbols, &cancelled)?;
    }
    reads.place_sources(&mut symbols);
    warnings.extend(reads.moving_sources());
    Ok(SymbolCandidateReads {
        context: None,
        revision: served,
        symbols,
        warnings,
    })
}

/// One requested symbol with its selected source, and the publication its edges come from.
type SymbolPublication = (
    rift_protocol::symbol_read::SymbolCandidatesParams,
    rift_provider::OccurrencePublication,
);

/// The names a project writes for the declaration of a library symbol.
type WrittenNames = std::collections::BTreeMap<SymbolAddress, Vec<SymbolAddress>>;

/// What one edges read answers from: the accepted workspace, the publication of
/// each symbol, and the declarations of its outside targets. The records keep the library
/// names the project writes, so the edges and their order do not depend on the global index.
struct EdgeEvidence {
    warnings: Vec<ReadWarning>,
    resolved: crate::server::ResolvedWorkspace,
    symbols: Arc<Vec<SymbolPublication>>,
    standard: StandardTargets,
}

/// Which edges one read answers.
#[derive(Clone, Copy, Debug)]
enum EdgeCut {
    /// All edges, each occurrence with its line, with the edges the language engines add: the
    /// read of `edges`.
    Answer,
    /// All edges the index knows, without the lines: the read of `symbols`, which waits for no
    /// language engine.
    Every,
}

impl EdgeCut {
    /// Waits for `read`, which computes a part of the edges. An answer of `edges` is refused at
    /// `deadline`, also while `read` still runs. The read of `symbols` is part of an answer that
    /// has begun and shares the deadline of that answer.
    async fn read_by<T>(
        self,
        deadline: crate::server::RequestDeadline,
        read: impl Future<Output = T>,
    ) -> Result<T, super::ToolFailure> {
        // A read spanning both phases is already bounded by timed_request.
        // Capturing the index deadline here would cut the edge walk short.
        if matches!(self, Self::Every)
            || crate::server::REQUEST_TIME
                .try_with(|time| time.index.at == deadline.at())
                .unwrap_or(false)
        {
            return Ok(read.await);
        }
        crate::blocking::answered_by(deadline.at(), read)
            .await
            .map_err(|late| edge_answer::late_answer(late, deadline))
    }
}

#[cfg(test)]
tokio::task_local! {
    /// Counts the edge publications one request builds.
    static PUBLICATIONS: Arc<std::sync::atomic::AtomicUsize>;
    /// Counts how often one request turns its edge publications into edges.
    static PROJECTIONS: Arc<std::sync::atomic::AtomicUsize>;
}

fn edge_targets(
    reads: &rift_server::ReadService,
    symbols: &[SymbolPublication],
    written: &WrittenNames,
) -> (TargetOwners, EngineTargets) {
    let owners = reads.external_target_owners_of(other_ends(symbols, written));
    let engine = if owners.is_empty() {
        EngineTargets::default()
    } else {
        EngineTargets::of_records(edge_records(symbols))
    };
    (owners, engine)
}

fn edge_records(
    symbols: &[SymbolPublication],
) -> impl Iterator<Item = &rift_protocol::occurrence::StoredOccurrence> {
    symbols
        .iter()
        .flat_map(|(_, publication)| publication.records())
}

/// The records of `symbols` whose target is not the requested symbol itself, by its address or
/// by a name of `written`: a symbol that is asked for needs no other name.
fn other_ends<'held>(
    symbols: &'held [SymbolPublication],
    written: &'held WrittenNames,
) -> impl Iterator<Item = &'held rift_protocol::occurrence::StoredOccurrence> {
    symbols.iter().flat_map(move |(request, publication)| {
        let names = written.get(&request.fqdn);
        publication.records().iter().filter(move |record| {
            let target = &record.target.candidate.owner;
            target != &request.fqdn && !names.is_some_and(|names| names.contains(target))
        })
    })
}

/// Builds the publication of each request once, after its source selection, from the engine
/// claims and the names the project writes for an address.
fn edge_publications(
    reads: &rift_server::ReadService,
    requests: Vec<rift_protocol::symbol_read::SymbolCandidatesParams>,
    directions: &[rift_protocol::read::TraversalDirection],
    revision: Option<&rift_protocol::revision::Revision>,
    (claims, written): (&ProviderClaims, &WrittenNames),
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<SymbolPublication>, RiftError> {
    let (served, context) = (reads.served_revision()?, reads.local_context()?);
    let _ = reads.require_syntax_of_any(&requests)?;
    requests
        .into_iter()
        .map(|mut request| {
            let selected = retained::remote_selection(&request, claims).then(|| request.clone());
            if selected.is_some() {
                request.source = None;
                request.revision = None;
            }
            let revision = if selected.is_some() { None } else { revision };
            let request =
                select_source(reads, &served, revision, request.clone())?.map_err(|reason| {
                    reason.read_error("edges", &SymbolReadErrorContext::symbol(&request))
                })?;
            let mut publication =
                reads.edge_publication(&request, directions, &context, claims, cancelled)?;
            if publication.records().is_empty() {
                let names = written.get(&request.fqdn).map_or(&[][..], Vec::as_slice);
                let uses = reads.undeclared_publication(
                    selected.as_ref().unwrap_or(&request),
                    names,
                    &context,
                    claims,
                    cancelled,
                )?;
                publication = uses.unwrap_or(publication);
            }
            Ok((request, publication))
        })
        .collect()
}

/// `symbols` with each library symbol that analysis and a language engine both found under the
/// one name the project writes.
fn join_targets(
    symbols: Vec<SymbolPublication>,
    standard: &StandardTargets,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<SymbolPublication>, RiftError> {
    symbols
        .into_iter()
        .map(|(request, publication)| {
            if cancelled() {
                return errors::server::read_cancelled().fail();
            }
            let publication = publication
                .map_records_cancellable(|record| standard.write_as_project(record), cancelled)
                .map_err(|reason| {
                    reason.read_error("edges", &SymbolReadErrorContext::symbol(&request))
                })?;
            Ok((request, publication))
        })
        .collect()
}

/// Edges of the published claims alone, with no engine claims and no outside targets.
fn edge_read(
    reads: &rift_server::ReadService,
    params: &EdgesRequest,
    cut: EdgeCut,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<EdgesResult, RiftError> {
    let requests = params.fqdn.iter().map(|fqdn| params.candidate(fqdn));
    let symbols = edge_publications(
        reads,
        requests.collect(),
        &params.directions(),
        params.revision.as_ref(),
        (&ProviderClaims::default(), &WrittenNames::new()),
        cancelled,
    )?;
    let standard = StandardTargets::default();
    edge_pages(reads, params, &symbols, &standard, cut, cancelled)
}

/// Every edge of each symbol of `params` that `held` has, as `cut` says. The read stops soon
/// after `cancelled` holds.
fn edge_pages(
    reads: &rift_server::ReadService,
    params: &EdgesRequest,
    held: &[SymbolPublication],
    standard: &StandardTargets,
    cut: EdgeCut,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<EdgesResult, RiftError> {
    let (served, context) = (reads.served_revision()?, reads.local_context()?);
    let directions = params.directions();
    let mut symbols = Vec::with_capacity(params.fqdn.as_slice().len());
    for fqdn in &params.fqdn {
        if cancelled() {
            return rift_error::errors::server::read_cancelled().fail();
        }
        let Some((request, publication)) = held.iter().find(|(held, _)| held.fqdn == *fqdn) else {
            return Err(SymbolUnavailableReason::Selection.read_error(
                "edges",
                &SymbolReadErrorContext::symbol(&params.candidate(fqdn)),
            ));
        };
        let include = params.include.unwrap_or_default();
        let read = match cut {
            EdgeCut::Answer => {
                reads.every_placed_edge(publication, request, &directions, include, &context)?
            }
            EdgeCut::Every => {
                reads.every_published_edge(publication, request, &directions, include, &context)?
            }
        };
        symbols.push(read);
    }
    let undeclared = symbols.iter().filter(|read| {
        read.candidates
            .iter()
            .any(|candidate| candidate.sources.is_empty())
    });
    let claims = held
        .iter()
        .flat_map(|(_, publication)| publication.records())
        .filter(|record| record.provider != rift_protocol::read::EdgeProvider::Static)
        .map(|record| {
            (
                &record.target.candidate.owner,
                record.target.source.as_ref(),
                record.target.revision.as_ref(),
            )
        });
    let mut found = uses::lookup(reads, undeclared.map(|read| &read.fqdn), claims, cancelled)?;
    for read in &mut symbols {
        if let Some(uses) = found.remove(&read.fqdn) {
            read.library = uses.package();
            read.unreadable = uses.unreadable;
        }
    }
    reads.explain_missing_edges(&mut symbols, cancelled)?;
    Ok(EdgesResult {
        context: None,
        revision: served,
        symbols,
        warnings: standard.warning().into_iter().collect(),
        library: standard.library_warnings(),
    })
}

/// Flows over the published claims alone, with no engine claims and no outside targets.
fn flow_read_of_files(
    reads: &rift_server::ReadService,
    params: &FlowsToolParams,
    ends_at: std::time::Instant,
) -> Result<FlowsToolResult, RiftError> {
    flow_read(
        reads,
        params,
        &ProviderClaims::default(),
        &StandardTargets::default(),
        ends_at,
    )
}

fn flow_read(
    reads: &rift_server::ReadService,
    params: &FlowsToolParams,
    claims: &ProviderClaims,
    standard: &StandardTargets,
    ends_at: std::time::Instant,
) -> Result<FlowsToolResult, RiftError> {
    let (served, context) = (reads.served_revision()?, reads.local_context()?);
    let mut request = params.clone();
    for (argument, endpoint) in [("from", &mut request.from), ("to", &mut request.to)] {
        let Some(source) = endpoint.source_mut() else {
            continue;
        };
        match select_local_source(reads, &served, params.revision.as_ref(), source)? {
            Ok(selected) => *source = selected,
            Err(reason) => {
                return Err(reads.flow_endpoint_error(argument, endpoint, reason));
            }
        }
    }
    // The walk ends at the declaration the index names for `to`: a `std` address can be
    // defined in `core` or `alloc`.
    let written = standard.select_flow_end(&mut request.to);
    let mut answer = reads.flows_in_context(
        &request,
        &context,
        claims,
        |record| standard.apply_owned(record),
        Some(ends_at),
    )?;
    answer.warnings_mut().extend(
        claims
            .refusals
            .iter()
            .cloned()
            .map(|detail| ReadWarning::CapabilityUnavailable { detail }),
    );
    answer.echo(params);
    place_outside_hops(&mut answer, standard);
    if written.is_some() {
        end_at_requested(&mut answer, &params.to);
    }
    finish_flow(answer, params.revision.as_ref())
}

/// Gives the last step of each flow the address the request names, after the walk ended at
/// the declaration that defines it.
fn end_at_requested(answer: &mut FlowsToolResult, to: &FlowEndpoint) {
    let (FlowsToolResult::Flows { flows, .. }, FlowEndpoint::Symbol(to)) = (answer, to) else {
        return;
    };
    for step in flows.iter_mut().filter_map(|flow| flow.steps.last_mut()) {
        step.symbol.clone_from(to);
    }
}

/// Gives each step that stands on an accepted declaration outside the project its file, line
/// and release.
fn place_outside_hops(answer: &mut FlowsToolResult, standard: &StandardTargets) {
    let FlowsToolResult::Flows { flows, .. } = answer else {
        return;
    };
    for step in flows.iter_mut().flat_map(|flow| flow.steps.iter_mut()) {
        if step.path.is_some() {
            continue;
        }
        if let Some(place) = standard.place_of(&step.symbol) {
            step.path = Some(rift_protocol::read::ProjectPath(place.path));
            step.line = place.line;
            step.release = Some(place.release);
        }
    }
}

fn finish_flow(
    answer: FlowsToolResult,
    revision: Option<&rift_protocol::revision::Revision>,
) -> Result<FlowsToolResult, RiftError> {
    let FlowsToolResult::Unavailable {
        from, to, reason, ..
    } = &answer
    else {
        return Ok(answer);
    };
    let detail = format!(
        "from {}, to {}",
        SymbolReadErrorContext::endpoint(from).detail,
        SymbolReadErrorContext::endpoint(to).detail
    );
    Err(reason.read_error(
        "flows",
        &SymbolReadErrorContext {
            release: revision.map_or_else(
                || {
                    let endpoint = if from.source().is_some() { from } else { to };
                    SymbolReadErrorContext::endpoint(endpoint).release
                },
                ToString::to_string,
            ),
            selection: SymbolReadErrorContext::endpoint(from)
                .selection
                .or_else(|| SymbolReadErrorContext::endpoint(to).selection),
            ..SymbolReadErrorContext::new(&detail)
        },
    ))
}

/// The refusal of a release read that established no release.
/// The answer for a target the global index does not serve: the one of a library that no
/// reader holds, with no request made.
pub(in crate::server::candidates) fn unserved_target(
    owner: &rift_protocol::identity::SymbolAddressNamespace,
) -> super::ToolFailure {
    let release = match owner.namespace_iri() {
        Ok(release) => release,
        Err(error) => return read_failure(error),
    };
    read_failure(SymbolUnavailableReason::NoResultsFound.read_error(
        "select release",
        &SymbolReadErrorContext {
            release,
            ..SymbolReadErrorContext::new("release selection")
        },
    ))
}

fn unavailable_release(release: &str) -> super::ToolFailure {
    read_failure(SymbolUnavailableReason::ExactRelease.read_error(
        "select release",
        &SymbolReadErrorContext {
            release: release.to_owned(),
            ..SymbolReadErrorContext::new("release selection")
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blocking::WorkerLanes;
    use crate::server::ToolFailure;
    use rift_index::WorkspaceIndexLimits;
    use rift_protocol::mcp_edges::SymbolEdgesResult;
    use rift_protocol::symbol_read::SymbolCandidatesResult;
    use serde_json::json;
    use std::sync::Arc;
    use std::time::Duration;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// A hundred misses must not build the workspace use directory needed for edge pages.
    #[test]
    fn a_hundred_package_misses_only_read_the_usage_index() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname='fixture'\nversion='0.1.0'\nedition='2024'\n[lib]\npath='lib.rs'\n[dependencies]\nanyhow='1'\n",
        )?;
        std::fs::write(
            root.join("lib.rs"),
            "pub fn load() -> anyhow::Result<()> { Ok(()) }\n",
        )?;
        let reads = rift_server::ReadService::build(
            &root,
            WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::default(),
            rift_protocol::configuration::HistoryConfiguration::default(),
        )?;
        let addresses = (0..100)
            .map(|index| format!("rift://symbol/rust/anyhow#Reslut{index}"))
            .collect::<Vec<_>>();
        let params = serde_json::from_value(json!({"fqdn": addresses}))?;
        let read = |params: &SymbolsRequest| {
            candidate_read(
                &reads,
                params,
                MissingSymbols::Explained,
                |_| ProviderClaims::default(),
                &tokio_util::sync::CancellationToken::new(),
            )
        };
        assert!(!reads.workspace_index().uses_prepared());
        let answer = read(&params)?;
        assert_eq!(answer.symbols.len(), 100);
        assert!(answer.symbols.iter().all(|entry| !entry.closest.is_empty()));
        assert!(!reads.workspace_index().uses_prepared());
        let params = serde_json::from_value(json!({"fqdn": "rift://symbol/rust/anyhow#Result"}))?;
        let used = read(&params)?;
        let library = used.symbols[0]
            .library
            .as_ref()
            .ok_or("manifest requirement")?;
        assert_eq!(library.name, "anyhow");
        assert_eq!(library.version.as_deref(), Some("1"));
        assert!(!reads.workspace_index().uses_prepared());
        Ok(())
    }

    #[test]
    fn exact_reads_use_the_configured_registry_when_unselected() -> TestResult {
        use rift_protocol::configuration::RegistryConfiguration;
        use rift_protocol::identity::Registry;

        let context = rift_dependency::DependencyContext::default();
        let configured = Registry::parse("registry.example/team")?;
        let explicit = Registry::parse("npmjs.org")?;
        let defaults = RegistryConfiguration {
            npm: Some(configured.clone()),
            ..RegistryConfiguration::default()
        };
        for (mut registry, expected) in [(None, configured), (Some(explicit.clone()), explicit)] {
            let mut revision = None;
            select_package_release(
                &defaults,
                &context,
                &rift_protocol::identity::SymbolNamespace::Package {
                    manager: "npm".into(),
                    registry: (),
                    name: "example".into(),
                },
                &mut registry,
                &mut revision,
            )?;
            assert_eq!(registry, Some(expected));
            assert!(revision.is_none());
        }
        Ok(())
    }

    async fn read_one(
        server: &RiftMcp,
        params: SymbolsRequest,
    ) -> Result<SymbolCandidatesResult, ToolFailure> {
        let Json(mut answer) = server.read_symbols(params).await?;
        assert_eq!(
            answer.symbols.len(),
            1,
            "one requested id answers one entry"
        );
        Ok(answer.symbols.remove(0))
    }

    #[test]
    fn release_rust_alternatives_are_siblings_of_the_exact_missing_path() {
        let parse = |tail: &str| {
            rift_protocol::identity::SymbolAddress::parse(&format!(
                "rift://symbol/rust/beacon#A/{tail}"
            ))
            .expect("address")
        };
        let bare = parse("name");
        for name in ["name@field", "name@value", "name@trait(P)"] {
            let other = parse(name);
            assert!(super::rust_alternative(&bare, &other));
            assert!(super::rust_namespace_probes(&other).is_empty());
        }
        assert!(super::rust_namespace_probes(&bare).contains(&parse("name@value")));
        for name in ["name", "name2@field", "name@field/child"] {
            assert!(!super::rust_alternative(&bare, &parse(name)));
        }
    }

    fn request() -> TestResult<SymbolsRequest> {
        Ok(serde_json::from_value(json!({
            "fqdn": "rift://symbol/typescript/index#known",
            "include": ["signatures", "documentation"]
        }))?)
    }

    async fn fixture() -> TestResult<(tempfile::TempDir, RiftMcp)> {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function known(x: number) { return x; }\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        Ok((directory, server))
    }

    #[tokio::test]
    async fn flow_source_revision_failure_names_the_source() -> TestResult {
        let (_directory, server) =
            edge_server("export function known(x: number) { return x; }\n").await?;
        let resolved = server
            .published_workspace(
                crate::server::wire::ErrorPhase::Read,
                server.request_deadline().await,
                crate::server::StoreRead::Rows,
            )
            .await?;
        let source = format!(
            "rift://source?namespace=local&revision={}&path=index.ts",
            "1f2080e4".repeat(5)
        );
        let params = serde_json::from_value(json!({
            "from": source,
            "to": "rift://symbol/typescript/index#known"
        }))?;
        let ends_at = server.request_deadline().await.at().into_std();
        let error = flow_read(
            &resolved.published.reads,
            &params,
            &ProviderClaims::default(),
            &StandardTargets::default(),
            ends_at,
        )
        .expect_err("source belongs to another revision");
        assert_eq!(error.slug(), errors::server::read_selection::SLUG);
        assert!(error.to_string().contains(&format!("source {source}")));
        Ok(())
    }

    #[tokio::test]
    async fn one_failed_selection_fails_the_whole_symbol_and_edge_list() -> TestResult {
        let (_directory, server) = fixture().await?;
        let request = json!({
            "fqdn": ["rift://symbol/typescript/index#known", "rift://symbol/typescript/index#missing"],
            "source": "rift://source?namespace=local&path=index.ts"
        });
        let symbols: SymbolsRequest = serde_json::from_value(request.clone())?;
        let edges: EdgesRequest = serde_json::from_value(request)?;
        let Err(ToolFailure::Registered(symbols, _)) = server.read_symbols(symbols).await else {
            return Err("a failed selection must fail the symbol list".into());
        };
        let Err(ToolFailure::Registered(edges, _)) = server.read_edges(edges).await else {
            return Err("a failed selection must fail the edge list".into());
        };
        for failure in [symbols, edges] {
            assert_eq!(
                failure.registered().slug(),
                errors::server::read_selection::SLUG
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn exact_source_uses_the_accepted_publication_after_a_file_edit() -> TestResult {
        let (directory, server) = fixture().await?;
        let phase = crate::server::wire::ErrorPhase::Read;
        let current = server
            .published_workspace(
                phase,
                server.request_deadline().await,
                crate::server::StoreRead::Rows,
            )
            .await?;
        assert!(current.published.preparation.is_none());
        let params = request()?;
        let accepted = server
            .symbols_in_publication(&current, params.clone(), MissingSymbols::Explained)
            .await?
            .0;
        let [
            SymbolCandidatesResult {
                fqdn, candidates, ..
            },
        ] = accepted.symbols.as_slice()
        else {
            return Err("the verified current snapshot must establish the symbol".into());
        };
        assert_eq!(fqdn, &params.fqdn.as_slice()[0]);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].sources.len(), 1);
        let source = &candidates[0].sources[0];
        assert_eq!(
            source.uri.target(),
            &rift_protocol::identity::SourceTarget::Path("index.ts".into())
        );
        assert_eq!(
            source.uri.range().ok_or("source range")?.start,
            "export ".len() as u64
        );
        assert_eq!(source.uri.selector("project"), Some("local"));
        assert_eq!(source.uri.selector("worktree"), Some("local"));
        let resource = server.read_source_resource(&source.uri.to_string()).await?;
        let [rmcp::model::ResourceContents::TextResourceContents { text, .. }] =
            resource.contents.as_slice()
        else {
            return Err("source bytes".into());
        };
        assert_eq!(text, "function known(x: number) { return x; }");
        let selected = rift_protocol::identity::SourceAddress::builder(
            rift_protocol::identity::SourceNamespace::Local,
            source.uri.target().clone(),
        )
        .selector(
            "worktree",
            directory
                .path()
                .canonicalize()?
                .to_str()
                .ok_or("root text")?,
        )
        .build()?;
        let mut selected_params = params.clone();
        selected_params.source = Some(selected);
        assert_eq!(server.read_symbols(selected_params).await?.0, accepted);
        assert_eq!(
            accepted.symbols[0],
            read_one(&server, params.clone()).await?
        );

        std::fs::write(
            directory.path().join("index.ts"),
            "export function known() {}\n",
        )?;
        assert_eq!(
            accepted,
            server
                .symbols_in_publication(&current, params, MissingSymbols::Explained)
                .await?
                .0
        );
        Ok(())
    }

    /// The single candidate of `name` in `answer`'s first entry.
    fn only_candidate<'a>(
        answer: &'a EdgesResult,
        name: &str,
    ) -> TestResult<&'a rift_protocol::mcp_edges::CandidateEdges> {
        match answer.symbols.as_slice() {
            [SymbolEdgesResult { candidates, .. }] if candidates.len() == 1 => Ok(&candidates[0]),
            other => Err(format!("one candidate of {name}: {other:#?}").into()),
        }
    }

    /// The `calls` edges of `candidate`. Calls also read their callee name.
    fn calls(
        candidate: &rift_protocol::mcp_edges::CandidateEdges,
    ) -> Vec<&rift_protocol::mcp_edges::CandidateEdge> {
        candidate
            .edges
            .iter()
            .filter(|edge| edge.kind.0 == "calls")
            .collect()
    }

    async fn edge_server(body: &str) -> TestResult<(tempfile::TempDir, RiftMcp)> {
        edge_server_with("", body).await
    }

    /// [`edge_server`] under the settings `configuration` adds.
    async fn edge_server_with(
        configuration: &str,
        body: &str,
    ) -> TestResult<(tempfile::TempDir, RiftMcp)> {
        edge_server_of("index.ts", configuration, body).await
    }

    /// [`edge_server_with`] whose one source is `file`.
    async fn edge_server_of(
        file: &str,
        configuration: &str,
        body: &str,
    ) -> TestResult<(tempfile::TempDir, RiftMcp)> {
        edge_server_with_dependency(file, configuration, body, None).await
    }

    /// The project declares the npm dependency whose uses the test reads.
    async fn edge_server_with_dependency(
        file: &str,
        configuration: &str,
        body: &str,
        dependency: Option<&str>,
    ) -> TestResult<(tempfile::TempDir, RiftMcp)> {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), configuration)?;
        if let Some(name) = dependency {
            let manifest = json!({"dependencies": { (name): "1.0.0" }});
            std::fs::write(directory.path().join("package.json"), manifest.to_string())?;
        }
        std::fs::write(directory.path().join(file), body)?;
        let server = settled_server(directory.path()).await?;
        Ok((directory, server))
    }

    /// The server over the files at `root`, once it has read them.
    async fn settled_server(root: &std::path::Path) -> TestResult<RiftMcp> {
        // Replayed setup events must not rebuild a preparation installed by the fixture.
        let server = Box::pin(RiftMcp::assemble_settled(
            crate::server::absolute_root(root)?,
            WorkspaceIndexLimits::default(),
            None,
            crate::identity::BuildCheckout::Unversioned,
            crate::validation::unwatched,
            crate::validation::LexicalLane::spawn,
            None,
        ))
        .await?;
        Ok(server
            .supervised()
            .await
            .with_settled_dependency_context()
            .await)
    }

    async fn read_edges_of(server: &RiftMcp, name: &str) -> TestResult<EdgesResult> {
        let params: EdgesRequest = serde_json::from_value(json!({
            "fqdn": format!("rift://symbol/typescript/index#{name}"),
            "include": {"providers": true}
        }))?;
        let Json(answer) = server.read_edges(params.clone()).await?;
        assert!(answer.is_valid_for_request(&params), "{answer:#?}");
        Ok(answer)
    }

    /// The answer of `symbols` for `name`, with the parts the tool shows.
    async fn symbols_of(
        server: &RiftMcp,
        name: &str,
    ) -> TestResult<rift_protocol::mcp_symbol::SymbolsResult> {
        symbols_at(server, &format!("rift://symbol/typescript/index#{name}")).await
    }

    /// [`symbols_of`] the address `symbol`.
    async fn symbols_at(
        server: &RiftMcp,
        symbol: &str,
    ) -> TestResult<rift_protocol::mcp_symbol::SymbolsResult> {
        symbols_in(server, json!({"symbol": symbol}), None).await
    }

    /// The answer of `symbols` to `params` in the live files, or in those `revision` names.
    async fn symbols_in(
        server: &RiftMcp,
        params: serde_json::Value,
        revision: Option<rift_protocol::revision::Revision>,
    ) -> TestResult<rift_protocol::mcp_symbol::SymbolsResult> {
        let params: rift_protocol::mcp_symbol::SymbolsParams = serde_json::from_value(params)?;
        let request = params.request(revision)?;
        let Json(reads) = Box::pin(server.read_symbols(request.clone())).await?;
        let mut result = rift_protocol::mcp_symbol::SymbolsResult::present(reads, &params);
        server
            .attach_source_edges(&mut result, &params, &request)
            .await?;
        Ok(result)
    }

    /// An edit published between the symbols of an answer and their edges reaches neither:
    /// the edges are those of the text the answer shows. The next answer has the edit.
    #[tokio::test]
    async fn an_edit_between_symbols_and_their_edges_reaches_the_next_answer() -> TestResult {
        let calling = |callee: &str| {
            format!(
                "export function first() {{}}\nexport function second() {{}}\n\
                 export function hub() {{ {callee}(); }}\n"
            )
        };
        let callees = |shown: &rift_protocol::mcp_symbol::SymbolsResult| {
            shown.symbols[0].sources[0]
                .edges
                .as_ref()
                .and_then(|edges| edges.outgoing.as_ref())
                .map(|outgoing| {
                    outgoing
                        .items
                        .iter()
                        .filter(|edge| edge.kind == "calls")
                        .map(|edge| edge.symbol.as_str().to_owned())
                        .collect::<Vec<_>>()
                })
        };
        let address = |name: &str| format!("rift://symbol/typescript/index#{name}");
        let (directory, server) = edge_server(&calling("first")).await?;
        let params: rift_protocol::mcp_symbol::SymbolsParams =
            serde_json::from_value(json!({"symbol": address("hub")}))?;
        let request = params.request(None)?;
        let answer = server
            .under_one_deadline(Box::pin(async {
                let Json(reads) = Box::pin(server.read_symbols(request.clone())).await?;
                let mut result = rift_protocol::mcp_symbol::SymbolsResult::present(reads, &params);
                std::fs::write(directory.path().join("index.ts"), calling("second"))?;
                // Another request, in a task of its own, waits until the edit is published.
                let other = server.clone();
                let edited = tokio::spawn(async move {
                    symbols_of(&other, "hub")
                        .await
                        .map_err(|error| error.to_string())
                })
                .await??;
                assert_eq!(callees(&edited), Some(vec![address("second")]));
                server
                    .attach_source_edges(&mut result, &params, &request)
                    .await?;
                TestResult::Ok(result)
            }))
            .await?;
        assert_eq!(callees(&answer), Some(vec![address("first")]));
        let next = symbols_of(&server, "hub").await?;
        assert_eq!(callees(&next), Some(vec![address("second")]));
        Ok(())
    }

    /// Another reader takes the only worker again and again: the answer still has every edge and every place.
    #[tokio::test]
    async fn an_answer_keeps_its_edges_while_the_workers_stay_busy() -> TestResult {
        let (_directory, mut server) = edge_server(
            "export function first() {}\nexport function second() {}\n\
             export function hub() { first(); second(); }\n",
        )
        .await?;
        let expected = symbols_of(&server, "hub").await?;
        let outgoing = expected.symbols[0].sources[0]
            .edges
            .as_ref()
            .and_then(|edges| edges.outgoing.as_ref())
            .ok_or("the edges that leave `hub`")?;
        assert!(outgoing.items.len() >= 2, "{outgoing:#?}");
        assert!(outgoing.items.iter().all(|edge| edge.path.is_some()));

        server.lanes = WorkerLanes::isolated(1);
        let params: rift_protocol::mcp_symbol::SymbolsParams =
            serde_json::from_value(json!({"symbol": "rift://symbol/typescript/index#hub"}))?;
        let request = params.request(None)?;
        let answer = server
            .under_one_deadline(Box::pin(async {
                let Json(reads) = Box::pin(server.read_symbols(request.clone())).await?;
                let mut result = rift_protocol::mcp_symbol::SymbolsResult::present(reads, &params);
                let workers = Arc::clone(&server.lanes.read.operations);
                let mut held = Arc::clone(&workers).acquire_owned().await.ok();
                let other = tokio::spawn(async move {
                    while held.is_some() {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        // The waiting step gets the worker first, then this reader again.
                        drop(held.take());
                        held = Arc::clone(&workers).acquire_owned().await.ok();
                    }
                });
                let attached = server
                    .attach_source_edges(&mut result, &params, &request)
                    .await;
                other.abort();
                attached?;
                TestResult::Ok(result)
            }))
            .await?;
        assert_eq!(answer, expected);
        Ok(())
    }

    #[tokio::test]
    async fn a_source_places_at_most_the_cap_of_edges_by_lookup() -> TestResult {
        let (_directory, server) = edge_server("export function hub() {}\n").await?;
        let params: rift_protocol::mcp_symbol::SymbolsParams = serde_json::from_value(json!({
            "symbol": "rift://symbol/typescript/index#hub",
        }))?;
        let request = params.request(None)?;
        let near: rift_protocol::identity::SourceAddress =
            serde_json::from_value(json!("rift://source?namespace=local&path=index.ts"))?;
        let cap = edges_of_source::EDGES_EXAMINED_MAX;
        let mut edges = std::collections::BTreeMap::new();
        for index in 0..cap + 50 {
            let symbol: rift_protocol::identity::SymbolAddress = serde_json::from_value(json!(
                format!("rift://symbol/typescript/absent#missing{index:04}")
            ))?;
            edges.insert(("calls".to_owned(), symbol), None);
        }
        let deadline = server.request_deadline().await;
        let (group, examined) = server
            .edge_group(&request, &near, edges, false, deadline)
            .await?;
        assert_eq!(examined, cap);
        assert_eq!(group.total, u64::try_from(cap + 50)?);
        assert_eq!(group.items.len(), 5);
        assert!(group.items.iter().all(|item| item.path.is_none()));
        Ok(())
    }

    /// The edges a source shows are looked up before those it only counts, which are looked up
    /// when one of the first has no file.
    #[tokio::test]
    async fn a_source_places_the_edges_it_shows_first() -> TestResult {
        let names = (0..120)
            .map(|index| format!("caller{index:03}"))
            .collect::<Vec<_>>();
        let callers = names
            .iter()
            .map(|name| format!("export function {name}() {{ hub(); }}\n"))
            .collect::<Vec<_>>()
            .concat();
        let (_directory, server) =
            edge_server(&format!("export function hub() {{}}\n{callers}")).await?;
        let params: rift_protocol::mcp_symbol::SymbolsParams = serde_json::from_value(json!({
            "symbol": "rift://symbol/typescript/index#hub",
        }))?;
        let request = params.request(None)?;
        let near: rift_protocol::identity::SourceAddress =
            serde_json::from_value(json!("rift://source?namespace=local&path=index.ts"))?;
        for (absent, looked_up) in [(0, 5), (2, 100)] {
            // The address of a symbol without a file orders before every caller.
            let addresses = (0..absent)
                .map(|index| format!("rift://symbol/typescript/absent#missing{index}"))
                .chain(
                    names
                        .iter()
                        .map(|name| format!("rift://symbol/typescript/index#{name}")),
                );
            let mut edges = std::collections::BTreeMap::new();
            for address in addresses {
                let symbol: rift_protocol::identity::SymbolAddress =
                    serde_json::from_value(json!(address))?;
                edges.insert(("calls".to_owned(), symbol), None);
            }
            let deadline = server.request_deadline().await;
            let (group, examined) = server
                .edge_group(&request, &near, edges, false, deadline)
                .await?;
            assert_eq!(group.total, 120 + absent);
            let shown = group
                .items
                .iter()
                .map(|item| (item.symbol.as_str().rsplit('#').next(), item.line))
                .collect::<Vec<_>>();
            let expected = names
                .iter()
                .map(|name| Some(name.as_str()))
                .zip((2..).map(Some))
                .take(5)
                .collect::<Vec<_>>();
            assert_eq!(shown, expected, "{absent} edges without a file");
            assert_eq!(examined, looked_up, "{absent} edges without a file");
        }
        Ok(())
    }

    /// A spent deadline refuses project places; library places require no project read.
    #[tokio::test]
    async fn a_spent_deadline_refuses_project_places_and_keeps_library_edges() -> TestResult {
        let (_directory, server) =
            edge_server("export function hub() {}\nexport function caller() { hub(); }\n").await?;
        let params: rift_protocol::mcp_symbol::SymbolsParams = serde_json::from_value(json!({
            "symbol": "rift://symbol/typescript/index#hub",
        }))?;
        let request = params.request(None)?;
        let near: rift_protocol::identity::SourceAddress =
            serde_json::from_value(json!("rift://source?namespace=local&path=index.ts"))?;
        let caller: rift_protocol::identity::SymbolAddress =
            serde_json::from_value(json!("rift://symbol/typescript/index#caller"))?;
        let edges = std::collections::BTreeMap::from([(("calls".to_owned(), caller), None)]);
        let reads = crate::server::AnswerReads::default();
        crate::server::ANSWER_READS
            .scope(reads, async {
                // As in an answer, the text resolved the publication before the deadline ended.
                Box::pin(server.read_symbols(request.clone())).await?;
                let spent = crate::server::RequestDeadline::starting(std::time::Duration::ZERO);
                let group = server.edge_group(&request, &near, edges.clone(), false, spent);
                let error = crate::server::LIST_DEADLINE
                    .scope(spent, group)
                    .await
                    .expect_err("project places require a read before the deadline");
                let crate::server::ToolFailure::Registered(failure, _) = error else {
                    return Err("a registered deadline refusal is required".into());
                };
                assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
                let group = server.edge_group(&request, &near, edges, true, spent);
                let (group, examined) = crate::server::LIST_DEADLINE.scope(spent, group).await?;
                assert_eq!(group.total, 1);
                assert_eq!(group.items[0].line, None);
                assert_eq!(examined, 0);
                TestResult::Ok(())
            })
            .await
    }

    /// Edges that have not been read when the request deadline ends refuse the whole answer.
    #[tokio::test]
    async fn a_spent_deadline_refuses_the_edges_of_a_source() -> TestResult {
        let (_directory, server) =
            edge_server("export function hub() {}\nexport function caller() { hub(); }\n").await?;
        let params: rift_protocol::mcp_symbol::SymbolsParams = serde_json::from_value(json!({
            "symbol": "rift://symbol/typescript/index#hub",
        }))?;
        let request = params.request(None)?;
        let reads = crate::server::AnswerReads::default();
        let result = crate::server::ANSWER_READS
            .scope(reads, async {
                let Json(reads) = Box::pin(server.read_symbols(request.clone())).await?;
                let mut result = rift_protocol::mcp_symbol::SymbolsResult::present(reads, &params);
                let spent = crate::server::RequestDeadline::starting(std::time::Duration::ZERO);
                let edges = server.attach_source_edges(&mut result, &params, &request);
                crate::server::LIST_DEADLINE.scope(spent, edges).await?;
                Ok::<_, crate::server::ToolFailure>(result)
            })
            .await
            .expect_err("the edge read cannot begin after the deadline");
        let crate::server::ToolFailure::Registered(failure, _) = result else {
            return Err("a registered deadline refusal is required".into());
        };
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        Ok(())
    }

    #[tokio::test]
    async fn an_edge_walk_can_outlast_the_index_deadline() -> TestResult {
        let (_directory, server) = edge_server_with(
            "[server.timeouts]\nindex = '1s'\nedges = '2s'\n",
            "export function hub() {}\n",
        )
        .await?;
        tokio::time::pause();
        let arrived = tokio::time::Instant::now();
        let answer = async {
            let deadline = server.request_deadline().await;
            let walk = async {
                crate::server::REQUEST_TIME.with(crate::server::RequestTime::start_tool);
                std::future::pending::<()>().await;
            };
            EdgeCut::Answer.read_by(deadline, walk).await
        };
        let result = server.timed_request(arrived, "edges", answer).await;
        assert!(arrived.elapsed() >= Duration::from_secs(2), "{result:?}");
        let failure = result.expect_err("the edge walk used its whole budget");
        assert!(failure.to_string().contains("server.timeouts.edges"));
        Ok(())
    }

    /// #2082: Git-state edges leave a held worker queue at the answer deadline.
    #[tokio::test]
    async fn git_state_edges_end_at_the_deadline() -> TestResult {
        let (_directory, mut server) = edge_server("export function hub() {}\n").await?;
        server.lanes = WorkerLanes::isolated(1);
        let _held = Arc::clone(&server.lanes.read.operations)
            .acquire_owned()
            .await?;
        // The SQLite worker starts on a real thread. Pause only once the server is ready.
        tokio::time::pause();
        for (cached, submodule) in [(false, None), (true, None), (false, Some("vendor/lib"))] {
            let selection = rift_server::SourceStateSelection {
                revision: (!cached && submodule.is_none())
                    .then(|| rift_protocol::read::RevisionId("HEAD".to_owned())),
                cached,
                submodule: submodule.map(str::to_owned),
            };
            let params: EdgesRequest = serde_json::from_value(json!({
                "fqdn": "rift://symbol/typescript/index#hub"
            }))?;
            let deadline = crate::server::RequestDeadline::starting(Duration::from_secs(1));
            let read = EdgeCut::Answer.read_by(
                deadline,
                Box::pin(server.edges_in_state(selection, params, EdgeCut::Answer)),
            );
            let mut read = Box::pin(read);
            assert!(futures_util::poll!(read.as_mut()).is_pending());
            // Wait for the timer driver to process this instant before polling the read.
            tokio::time::sleep_until(deadline.at()).await;
            let std::task::Poll::Ready(Err(failure)) = futures_util::poll!(read.as_mut()) else {
                return Err("the deadline must end the Git-state answer".into());
            };
            let super::super::ToolFailure::Registered(error, _) = failure else {
                return Err("a registered refusal".into());
            };
            assert_eq!(error.slug(), errors::server::read_unavailable::SLUG);
        }
        Ok(())
    }

    /// #2082: edge publication observes cancellation before it walks the snapshot.
    #[tokio::test]
    async fn a_cancelled_snapshot_edge_read_returns_its_worker() -> TestResult {
        let (_directory, server) = edge_server("export function hub() {}\n").await?;
        let resolved = server
            .published_workspace(
                crate::server::wire::ErrorPhase::Read,
                server.request_deadline().await,
                crate::server::StoreRead::Unread,
            )
            .await?;
        let reads = Arc::clone(&resolved.published.reads);
        let params: EdgesRequest = serde_json::from_value(json!({
            "fqdn": "rift://symbol/typescript/index#hub"
        }))?;
        let error = server
            .lanes
            .read
            .run_while_awaited("cancelled edges", move |_| {
                edge_read(&reads, &params, EdgeCut::Answer, &|| true)
            })
            .await
            .expect_err("a cancelled edge read");
        assert_eq!(error.slug(), errors::server::read_cancelled::SLUG);
        assert!(
            Arc::clone(&server.lanes.read.operations)
                .try_acquire_owned()
                .is_ok()
        );
        Ok(())
    }

    /// A ready snapshot also refuses unread edges once the request deadline has ended.
    #[tokio::test]
    async fn a_spent_deadline_refuses_the_edges_in_a_snapshot() -> TestResult {
        use rift_protocol::revision::Revision;

        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        crate::server::hermetic_workspace(directory.path(), "[global]\nenabled = false\n")?;
        let source = directory.path().join("index.ts");
        let body = "export function leaf() {}\nexport function hub() { leaf(); }\n\
                    export function caller() { hub(); }\n";
        std::fs::write(&source, body)?;
        rift_history::fixture::commit_all(directory.path(), "call in a row");
        // The live lines differ, so a place read from the live file is not taken for one in Git.
        std::fs::write(&source, format!("\n\n{body}"))?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let commit = rift_history::Repository::open(directory.path())?
            .resolve("HEAD")?
            .commit_id();
        let params: rift_protocol::mcp_symbol::SymbolsParams = serde_json::from_value(json!({
            "symbol": "rift://symbol/typescript/index#hub",
        }))?;
        for revision in [Revision::commit(&commit)?, Revision::staged()] {
            let request = params.request(Some(revision))?;
            for spent in [false, true] {
                let reads = crate::server::AnswerReads::default();
                let answer = crate::server::ANSWER_READS.scope(reads, async {
                    let Json(reads) = Box::pin(server.read_symbols(request.clone())).await?;
                    let mut result =
                        rift_protocol::mcp_symbol::SymbolsResult::present(reads, &params);
                    let deadline = if spent {
                        crate::server::RequestDeadline::starting(std::time::Duration::ZERO)
                    } else {
                        server.request_deadline().await
                    };
                    let edges = server.attach_source_edges(&mut result, &params, &request);
                    crate::server::LIST_DEADLINE.scope(deadline, edges).await?;
                    Ok::<_, crate::server::ToolFailure>(result)
                });
                let result = Box::pin(crate::server::one_source_state(answer)).await;
                if spent {
                    let error = result.expect_err("the snapshot's unread edges meet the deadline");
                    let crate::server::ToolFailure::Registered(failure, _) = error else {
                        return Err("a registered deadline refusal is required".into());
                    };
                    assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
                } else {
                    let result = result?;
                    let edges = result.symbols[0].sources[0].edges.as_ref().ok_or("edges")?;
                    assert!(
                        edges.incoming.items.iter().any(|edge| {
                            edge.symbol.as_str().ends_with("#caller") && edge.line == Some(3)
                        }),
                        "{edges:?}"
                    );
                }
            }
        }
        Ok(())
    }

    /// Place collection skips a declaration gap and preserves every other failure.
    #[tokio::test]
    async fn place_collection_retains_good_candidates_and_refuses_selection_failures() -> TestResult
    {
        let (_directory, server) = edge_server(FAN).await?;
        let reads = Arc::clone(&server.published.read().await.current.reads);
        let hub = SymbolAddress::parse("rift://symbol/typescript/index#hub")?;
        let params: SymbolsRequest = serde_json::from_value(json!({"fqdn": hub}))?;
        let held = candidate_read(
            &reads,
            &params,
            MissingSymbols::Explained,
            |_| ProviderClaims::default(),
            &tokio_util::sync::CancellationToken::new(),
        )?;
        let request = params.candidate(&hub);
        let gap = || {
            SymbolUnavailableReason::NoResultsFound
                .read_error("symbols", &SymbolReadErrorContext::symbol(&request))
        };
        let collected = [Err(gap()), Ok(held.symbols[0].clone())]
            .into_iter()
            .map(|read| MissingSymbols::Places.accept(&hub, read))
            .filter_map(Result::transpose)
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(collected.len(), 1);
        assert_eq!(collected[0].fqdn, hub);
        assert_eq!(collected[0].candidates[0].sources[0].line, Some(4));
        for missing in [
            MissingSymbols::Unexplained,
            MissingSymbols::Explained,
            MissingSymbols::WithLibraries,
        ] {
            assert_eq!(
                missing
                    .accept(&hub, Err(gap()))
                    .expect_err("strict read")
                    .slug(),
                errors::server::read_no_results::SLUG
            );
        }
        let source = &held.symbols[0].candidates[0].sources[0].uri;
        let params: SymbolsRequest = serde_json::from_value(json!({
            "fqdn": ["rift://symbol/typescript/index#a", hub], "source": source,
        }))?;
        for missing in [
            MissingSymbols::Places,
            MissingSymbols::Unexplained,
            MissingSymbols::Explained,
            MissingSymbols::WithLibraries,
        ] {
            assert_eq!(
                candidate_read(
                    &reads,
                    &params,
                    missing,
                    |_| ProviderClaims::default(),
                    &tokio_util::sync::CancellationToken::new()
                )
                .expect_err("wrong source must fail")
                .slug(),
                errors::server::read_selection::SLUG
            );
        }
        Ok(())
    }

    /// A source whose address names a commit or the staged files has its edges placed in these
    /// files, also when the request names no context.
    #[tokio::test]
    async fn a_source_in_git_places_its_edges_there_without_a_context() -> TestResult {
        use rift_protocol::revision::Revision;

        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        crate::server::hermetic_workspace(directory.path(), "[global]\nenabled = false\n")?;
        let file = directory.path().join("index.ts");
        let body = "export function hub() {}\nexport function caller() { hub(); }\n";
        std::fs::write(&file, body)?;
        rift_history::fixture::commit_all(directory.path(), "call");
        std::fs::write(&file, format!("\n\n{body}"))?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let commit = rift_history::Repository::open(directory.path())?
            .resolve("HEAD")?
            .commit_id();
        let hub = "rift://symbol/typescript/index#hub";
        for (revision, selector) in [
            (Revision::commit(&commit)?, "revision"),
            (Revision::staged(), "cached"),
        ] {
            let params = json!({"symbol": hub});
            let expected = symbols_in(&server, params.clone(), Some(revision.clone())).await?;
            let expected = &expected.symbols[0].sources[0];
            assert!(expected.source.selector(selector).is_some(), "{expected:?}");
            let alone = json!({"symbol": hub, "source": expected.source});
            let shown = symbols_in(&server, alone.clone(), None).await?;
            let edges = shown.symbols[0].sources[0].edges.as_ref();
            let edges = edges.ok_or("the edges of the source")?;
            assert!(
                edges
                    .incoming
                    .items
                    .iter()
                    .any(|edge| edge.symbol.as_str().ends_with("#caller") && edge.line == Some(2)),
                "{selector}: {edges:#?}"
            );
            assert_eq!(Some(edges), expected.edges.as_ref(), "{selector}");

            let mut answers = Vec::new();
            for (params, revision) in [(params, Some(revision)), (alone, None)] {
                let params: rift_protocol::mcp_edges::EdgesParams = serde_json::from_value(params)?;
                let request = params.request(revision)?;
                let answer = Box::pin(server.edges_answer(request, &params)).await?;
                answers.push(serde_json::to_value(&answer.symbols)?);
            }
            assert_eq!(answers[0], answers[1], "{selector}");
        }
        Ok(())
    }

    /// Each child state places its symbols in the selected child commit, even when the
    /// surrounding workspace declares the same address at another line.
    #[tokio::test]
    async fn a_source_in_a_submodule_places_its_edges_in_the_selected_child() -> TestResult {
        use rift_history::fixture;

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fixture::init(root);
        crate::server::hermetic_workspace(root, "[global]\nenabled = false\n")?;
        std::fs::write(root.join("index.ts"), "export function hub() {}\n")?;
        let child = root.join("child");
        std::fs::create_dir(&child)?;
        fixture::init(&child);
        std::fs::write(child.join("index.ts"), "\n\nexport function hub() {}\n")?;
        fixture::commit_all(&child, "first child");
        fixture::git(root, &["add", "index.ts", "rift.toml", "child"]);
        fixture::git(root, &["commit", "-q", "-m", "record child"]);
        std::fs::write(child.join("index.ts"), "\n\n\n\nexport function hub() {}\n")?;
        fixture::commit_all(&child, "next child");
        let server = RiftMcp::build_settled(root, WorkspaceIndexLimits::default()).await?;
        let hub = SymbolAddress::parse("rift://symbol/typescript/index#hub")?;
        for (address, line) in [
            ("rift://source?namespace=local&path=index.ts", 1),
            (
                "rift://source?namespace=local&submodule=child&path=index.ts",
                5,
            ),
            (
                "rift://source?namespace=local&submodule=child&cached=true&path=index.ts",
                3,
            ),
            (
                "rift://source?namespace=local&submodule=child&revision=HEAD&path=index.ts",
                3,
            ),
        ] {
            let source = serde_json::from_value(json!(address))?;
            let found = server
                .local_sources_of((None, Some(&source)), std::slice::from_ref(&hub))
                .await?;
            let places = found.get(&hub).ok_or("the symbol has a place")?;
            assert_eq!(places.len(), 1, "{address}");
            assert_eq!(places[0].line, Some(line), "{address}");
            let path = if source.selector("submodule").is_some() {
                "child/index.ts"
            } else {
                "index.ts"
            };
            assert_eq!(places[0].path, path, "{address}");
        }
        Ok(())
    }

    /// An edge into a library reaches no symbol of the project. The lookup of its place shows no
    /// closest symbols, so it reads none: they take a pass over every symbol of the project.
    #[tokio::test]
    async fn an_edge_into_a_library_reads_no_closest_symbols() -> TestResult {
        let (_directory, server) = edge_server_of(
            "index.js",
            "[global]\nenabled = false\n",
            "import { readFileSync } from 'node:fs';\n\
             export function reader() { return readFileSync('a'); }\n",
        )
        .await?;
        let closest = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let symbol = json!({"symbol": "rift://symbol/javascript/index#reader"});
        let answer = edges_of_source::CLOSEST_READS
            .scope(Arc::clone(&closest), symbols_in(&server, symbol, None))
            .await?;
        let outgoing = answer.symbols[0].sources[0]
            .edges
            .as_ref()
            .and_then(|edges| edges.outgoing.as_ref())
            .ok_or("the edges that leave `reader`")?;
        let library = outgoing
            .items
            .iter()
            .find(|edge| edge.symbol.as_str() == "rift://symbol/javascript/fs#readFileSync")
            .ok_or_else(|| format!("the use of the library: {outgoing:#?}"))?;
        assert!(library.path.is_none(), "{library:#?}");
        assert_eq!(closest.load(std::sync::atomic::Ordering::Relaxed), 0);
        Ok(())
    }

    /// A list keeps its other symbols beside one whose file cannot be opened, and `symbols` and
    /// `edges` name that file.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_symbol_in_a_closed_file_names_the_file_among_others() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        crate::server::hermetic_workspace(root, "")?;
        std::fs::write(root.join("index.ts"), "export function known() {}\n")?;
        std::fs::write(root.join("closed.ts"), "export function inner() {}\n")?;
        let mode = std::fs::Permissions::from_mode;
        std::fs::set_permissions(root.join("closed.ts"), mode(0o000))?;
        let server = settled_server(root).await?;
        let addresses = [
            "rift://symbol/typescript/index#known",
            "rift://symbol/typescript/closed#inner",
            "rift://symbol/typescript/index#knwn",
        ];
        let symbols = symbols_in(&server, json!({"symbol": addresses}), None).await?;
        let edges = serde_json::from_value(json!({"symbol": addresses}))?;
        let Json(edges) = Box::pin(server.edges(crate::parameters::Parameters(edges))).await?;
        let place = json!({"kind": "file", "path": "closed.ts"});
        let symbols = serde_json::to_value(symbols)?;
        let edges = serde_json::to_value(edges)?;
        for answer in [&symbols, &edges] {
            let entries = answer["symbols"].as_array().ok_or("a list of symbols")?;
            let [known, closed, missing] = entries.as_slice() else {
                return Err(format!("three entries: {answer}").into());
            };
            assert!(known["unreadable"].is_null(), "{known}");
            assert_eq!(closed["unreadable"], place, "{closed}");
            assert!(closed["closest"].is_null(), "{closed}");
            assert!(missing["unreadable"].is_null(), "{missing}");
            assert_eq!(missing["closest"][0], addresses[0], "{missing}");
        }
        Ok(())
    }

    /// Each missing address of a list gets the closest symbols it gets when it is asked alone,
    /// and a symbol between them stays as it is.
    #[tokio::test]
    async fn missing_symbols_of_a_list_answer_as_each_alone() -> TestResult {
        let (_directory, server) = edge_server(
            "export function load_config() {}\nexport function known() {}\nexport class Shape {}\n",
        )
        .await?;
        let addresses = [
            "rift://symbol/typescript/index#load_confg",
            "rift://symbol/typescript/index#known",
            "rift://symbol/typescript/index#Shap",
            "rift://symbol/python/index#known",
        ];
        let asked = |addresses: &[&str]| -> TestResult<SymbolsRequest> {
            Ok(serde_json::from_value(json!({ "fqdn": addresses }))?)
        };
        let Json(together) = server.read_symbols(asked(&addresses)?).await?;
        let mut alone = Vec::new();
        for address in addresses {
            alone.push(read_one(&server, asked(&[address])?).await?);
        }
        let closest = alone
            .iter()
            .map(|read| read.closest.first().map(SymbolAddress::as_str))
            .collect::<Vec<_>>();
        assert_eq!(
            closest,
            [
                Some("rift://symbol/typescript/index#load_config"),
                None,
                Some("rift://symbol/typescript/index#Shape"),
                None,
            ]
        );
        assert_eq!(together.symbols, alone);
        Ok(())
    }

    /// With a language engine that never ends its analysis, `symbols` answers without starting
    /// it, and the edges are those of a server without an engine. `edges` asks it.
    #[cfg(unix)]
    #[tokio::test]
    async fn symbols_leave_the_language_engine_to_edges() -> TestResult {
        use crate::parameters::Parameters;
        let body = "export function helper() {}\nexport function hub() { helper(); }\n\
                    export function caller() { hub(); }\n";
        let engine = tempfile::tempdir()?;
        let script = engine.path().join("engine.sh");
        let started = engine.path().join("started");
        let analyzing = crate::server::tests::ANALYZING_ENGINE;
        std::fs::write(&script, format!("echo start >> \"$1\"\n{analyzing}"))?;
        let configuration = format!(
            "[languages.typescript.lsp]\ncommand = ['sh', {}, {}]\n",
            serde_json::to_string(&script)?,
            serde_json::to_string(&started)?,
        );
        let symbol = json!({"symbol": "rift://symbol/typescript/index#hub"});
        let (_directory, alone) = edge_server(body).await?;
        let (_directory, server) = edge_server_with(&configuration, body).await?;
        let mut shown = Vec::new();
        for server in [&alone, &server] {
            let params = Parameters(serde_json::from_value(symbol.clone())?);
            let read = server.symbols(params, rmcp::model::Extensions::new());
            let Json(answer) = Box::pin(read).await?;
            shown.push(answer.symbols);
        }
        assert!(!started.exists(), "`symbols` asked the engine");
        let edges = shown[0][0].sources[0].edges.as_ref().ok_or("the edges")?;
        assert!(
            edges.incoming.total > 0 && edges.outgoing.as_ref().is_some_and(|out| out.total > 0),
            "{edges:#?}"
        );
        assert_eq!(shown[1], shown[0]);

        let params: rift_protocol::mcp_edges::EdgesParams = serde_json::from_value(symbol)?;
        let mut read = Box::pin(server.edges_answer(params.request(None)?, &params));
        crate::server::tests::waits_after(
            read.as_mut(),
            || started.exists(),
            "`edges` waits for the engine",
        )
        .await;
        drop(read);
        server.engine_pool().await.shutdown().await;
        Ok(())
    }

    #[tokio::test]
    async fn a_source_shows_5_edges_per_direction_with_their_totals() -> TestResult {
        use std::fmt::Write as _;
        let mut body = String::new();
        for index in 0..7 {
            writeln!(body, "export function callee{index}() {{}}").expect("write");
        }
        body.push_str("export function hub() {\n");
        for index in 0..7 {
            writeln!(body, "  callee{index}();").expect("write");
        }
        body.push_str("}\n");
        for index in 0..6 {
            writeln!(body, "export function caller{index}() {{ hub(); }}").expect("write");
        }
        let (_directory, server) = edge_server(&body).await?;
        let result = symbols_of(&server, "hub").await?;
        let [entry] = result.symbols.as_slice() else {
            return Err(format!("one symbol: {result:#?}").into());
        };
        let [source] = entry.sources.as_slice() else {
            return Err(format!("one source: {entry:#?}").into());
        };
        let edges = source.edges.as_ref().ok_or("edges")?;
        let outgoing = edges.outgoing.as_ref().ok_or("outgoing edges")?;
        assert_eq!(outgoing.items.len(), 5, "{edges:#?}");
        assert!(outgoing.total >= 7, "{edges:#?}");
        assert_eq!(edges.incoming.items.len(), 5, "{edges:#?}");
        assert!(edges.incoming.total >= 6, "{edges:#?}");
        Ok(())
    }

    #[tokio::test]
    async fn a_source_shows_its_edges_in_the_order_of_the_edges_tool() -> TestResult {
        use std::fmt::Write as _;
        let mut body = String::new();
        for index in (0..7).rev() {
            writeln!(body, "export function callee{index}() {{}}").expect("write");
        }
        body.push_str("export function hub() {\n");
        for index in 0..7 {
            writeln!(body, "  callee{index}();").expect("write");
        }
        body.push_str("}\n");
        let (_directory, server) = edge_server(&body).await?;
        let result = symbols_of(&server, "hub").await?;
        let shown = result
            .symbols
            .first()
            .and_then(|entry| entry.sources.first())
            .and_then(|source| source.edges.as_ref())
            .and_then(|edges| edges.outgoing.as_ref())
            .ok_or("outgoing edges of the source")?
            .items
            .iter()
            .map(|edge| edge.symbol.clone())
            .collect::<Vec<_>>();
        let params: rift_protocol::mcp_edges::EdgesParams = serde_json::from_value(json!({
            "symbol": "rift://symbol/typescript/index#hub",
            "direction": "out",
            "max_results": 5,
        }))?;
        let request = params.request(None)?;
        let answer = server.edges_answer(request, &params).await?;
        let listed = answer
            .symbols
            .first()
            .and_then(|entry| entry.edges.outgoing.as_ref())
            .ok_or("outgoing edges")?
            .items
            .iter()
            .map(|edge| edge.symbol.clone())
            .collect::<Vec<_>>();
        assert_eq!(shown.len(), 5, "{shown:?}");
        assert_eq!(shown, listed);
        Ok(())
    }

    #[tokio::test]
    async fn an_edge_stands_under_the_source_it_leaves_or_reaches() -> TestResult {
        let body = "export function helper() {}\nexport function other() {}\nexport type Label = { text: string };\nexport const Label = (text: string) => { helper(); return { text }; };\nexport function user() { return Label('a'); }\n";
        let (_directory, server) = edge_server(body).await?;
        let result = symbols_of(&server, "Label").await?;
        let [entry] = result.symbols.as_slice() else {
            return Err(format!("one symbol: {result:#?}").into());
        };
        assert_eq!(entry.sources.len(), 2, "{entry:#?}");
        let holding = |direction: fn(&rift_protocol::mcp_symbol::SourceEdges) -> &[_],
                       tail: &str| {
            entry
                .sources
                .iter()
                .filter(|source| {
                    source.edges.as_ref().is_some_and(|edges| {
                        direction(edges).iter().any(
                            |edge: &rift_protocol::mcp_symbol::SourceEdge| {
                                edge.symbol.as_str().ends_with(tail)
                            },
                        )
                    })
                })
                .count()
        };
        assert_eq!(
            holding(
                |edges| edges
                    .outgoing
                    .as_ref()
                    .map_or(&[], |group| group.items.as_slice()),
                "#helper"
            ),
            1,
            "{entry:#?}"
        );
        assert!(
            holding(|edges| &edges.incoming.items, "#user") >= 1,
            "{entry:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn edges_carry_every_established_kind_in_both_directions() -> TestResult {
        let (_directory, server) = edge_server(
            "export const limit = 3;\nexport class Base { open() { return 1; } }\nexport class Child extends Base { open() { return 2; } }\nexport function known() { return limit; }\n",
        )
        .await?;
        let kinds = |answer: &EdgesResult, name: &str| -> TestResult<Vec<(String, String)>> {
            Ok(only_candidate(answer, name)?
                .edges
                .iter()
                .map(|edge| (edge.kind.0.clone(), edge.to.as_str().to_owned()))
                .collect())
        };
        let child = read_edges_of(&server, "Child").await?;
        assert!(
            kinds(&child, "Child")?
                .iter()
                .any(|(kind, to)| kind == "extends" && to.ends_with("#Base")),
            "{child:#?}"
        );
        let method = kinds(&child, "Child")?
            .into_iter()
            .find(|(kind, to)| kind == "contains" && to.ends_with("open"))
            .ok_or(format!("Child contains open: {child:#?}"))?
            .1;
        let name = method.rsplit_once('#').ok_or("method address")?.1;
        let open = read_edges_of(&server, name).await?;
        assert!(
            kinds(&open, name)?
                .iter()
                .any(|(kind, to)| kind == "overrides" && to.contains("Base")),
            "{open:#?}"
        );
        let base = read_edges_of(&server, "Base").await?;
        let incoming = only_candidate(&base, "Base")?
            .edges
            .iter()
            .find(|edge| edge.kind.0 == "extends")
            .ok_or("incoming extends edge")?;
        assert!(
            incoming
                .from_symbol
                .as_ref()
                .is_some_and(|symbol| symbol.as_str().ends_with("#Child"))
        );
        let known = read_edges_of(&server, "known").await?;
        assert!(
            kinds(&known, "known")?
                .iter()
                .any(|(kind, to)| kind == "reads" && to.ends_with("#limit")),
            "{known:#?}"
        );
        Ok(())
    }

    /// The name of an overriding method is where its class contains it and where it overrides
    /// the base method. `edges` and `symbols` list each of the two at its own ends alone.
    #[tokio::test]
    async fn an_overriding_method_and_its_base_list_their_own_edges() -> TestResult {
        let (_directory, server) = edge_server(
            "export class Base { open() { return 1; } }\nexport class Child extends Base { open() { return 2; } }\n",
        )
        .await?;
        let class = |name: &str| format!("rift://symbol/typescript/index#{name}");
        let mut methods = Vec::new();
        for name in ["Base", "Child"] {
            let read = read_edges_of(&server, name).await?;
            let method = only_candidate(&read, name)?
                .edges
                .iter()
                .find(|edge| edge.kind.0 == "contains" && edge.to.as_str().ends_with("open"))
                .ok_or("the method of the class")?;
            methods.push(method.to.to_string());
        }
        let edge = |kind: &str, symbol: &str| (kind.to_owned(), symbol.to_owned());
        let expected = [
            (
                &methods[0],
                vec![
                    edge("contains", &class("Base")),
                    edge("overrides", &methods[1]),
                ],
                vec![],
            ),
            (
                &methods[1],
                vec![edge("contains", &class("Child"))],
                vec![edge("overrides", &methods[0])],
            ),
        ];
        for (method, incoming, outgoing) in expected {
            assert_eq!(
                listed_edges(&server, method).await?,
                (incoming.clone(), outgoing.clone()),
                "edges of {method}"
            );
            assert_eq!(
                shown_edges(&server, method).await?,
                (incoming, outgoing),
                "symbols of {method}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_source_shows_a_recursive_call_in_both_directions() -> TestResult {
        let (_directory, server) = edge_server(
            "export function down(step: number): number { return step ? down(step - 1) : 0; }\n",
        )
        .await?;
        let down = "rift://symbol/typescript/index#down";
        let call = ("calls".to_owned(), down.to_owned());
        for (incoming, outgoing) in [
            listed_edges(&server, down).await?,
            shown_edges(&server, down).await?,
        ] {
            assert!(incoming.contains(&call), "{incoming:?}");
            assert!(outgoing.contains(&call), "{outgoing:?}");
        }
        Ok(())
    }

    /// The kind and the symbol at the other end of each edge into a symbol, and out of it.
    type EdgeEnds = (Vec<(String, String)>, Vec<(String, String)>);

    /// The edges the `edges` tool lists for `symbol`.
    async fn listed_edges(server: &RiftMcp, symbol: &str) -> TestResult<EdgeEnds> {
        let params: rift_protocol::mcp_edges::EdgesParams =
            serde_json::from_value(json!({"symbol": symbol}))?;
        let request = params.request(None)?;
        let answer = Box::pin(server.edges_answer(request, &params)).await?;
        let edges = &answer.symbols.first().ok_or("the symbol")?.edges;
        let ends = |page: &rift_protocol::mcp_edges::EdgePage| {
            page.items
                .iter()
                .map(|item| (item.kind.clone(), item.symbol.to_string()))
                .collect()
        };
        Ok((
            ends(edges.incoming.as_ref().ok_or("incoming edges")?),
            ends(edges.outgoing.as_ref().ok_or("outgoing edges")?),
        ))
    }

    /// The edges `symbols` shows at the first source of `symbol`.
    async fn shown_edges(server: &RiftMcp, symbol: &str) -> TestResult<EdgeEnds> {
        let answer = symbols_at(server, symbol).await?;
        let edges = answer
            .symbols
            .first()
            .and_then(|entry| entry.sources.first())
            .and_then(|source| source.edges.as_ref())
            .ok_or("the edges of the source")?;
        let ends = |group: &rift_protocol::mcp_symbol::EdgeGroup| {
            group
                .items
                .iter()
                .map(|item| (item.kind.clone(), item.symbol.to_string()))
                .collect()
        };
        Ok((
            ends(&edges.incoming),
            ends(edges.outgoing.as_ref().ok_or("outgoing edges")?),
        ))
    }

    /// Asserts that `edges` and `symbols` list the edge from `from` to `to` at both ends.
    async fn assert_listed_at_both_ends(
        server: &RiftMcp,
        (from, kind, to): (&str, &str, &str),
    ) -> TestResult {
        let listed = (
            listed_edges(server, from).await?.1,
            listed_edges(server, to).await?.0,
        );
        let shown = (
            shown_edges(server, from).await?.1,
            shown_edges(server, to).await?.0,
        );
        for (tool, (outgoing, incoming)) in [("edges", listed), ("symbols", shown)] {
            assert!(
                outgoing.contains(&(kind.to_owned(), to.to_owned())),
                "{tool} of {from}: {outgoing:?}"
            );
            assert!(
                incoming.contains(&(kind.to_owned(), from.to_owned())),
                "{tool} of {to}: {incoming:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_name_inside_a_function_ends_its_own_edges() -> TestResult {
        let (_directory, server) = edge_server(
            "export class Rect {\n  constructor(readonly size: number) {}\n  area(): number { return this.size; }\n}\nexport function leaf(): number { const inner = 1; return inner; }\nexport function gives() { return { first: 1 }; }\n",
        )
        .await?;
        let module = "rift://symbol/typescript/index";
        let at = |name: &str| format!("{module}#{name}");
        for (from, kind, to) in [
            ("Rect", "contains", "Rect/size"),
            ("Rect/area", "reads", "Rect/size"),
            ("leaf", "contains", "leaf/inner"),
            ("leaf", "reads", "leaf/inner"),
            ("gives", "contains", "gives/first"),
        ] {
            assert_listed_at_both_ends(&server, (&at(from), kind, &at(to))).await?;
        }
        let edge = |kind: &str, symbol: String| (kind.to_owned(), symbol);
        let expected = (
            vec![edge("contains", module.to_owned())],
            vec![
                edge("contains", at("leaf/inner")),
                edge("reads", at("leaf/inner")),
            ],
        );
        assert_eq!(listed_edges(&server, &at("leaf")).await?, expected);
        assert_eq!(shown_edges(&server, &at("leaf")).await?, expected);
        Ok(())
    }

    #[tokio::test]
    async fn a_python_field_ends_its_own_edges() -> TestResult {
        let (_directory, server) = edge_server_of(
            "main.py",
            "",
            "class Discount:\n    def __init__(self, rate):\n        self.rate = rate\n\n    def apply(self):\n        return self.rate\n",
        )
        .await?;
        let rate = "rift://symbol/python/main#Discount/rate";
        for (from, kind) in [
            ("rift://symbol/python/main#Discount", "contains"),
            ("rift://symbol/python/main#Discount/apply", "reads"),
        ] {
            assert_listed_at_both_ends(&server, (from, kind, rate)).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn local_targets_are_named_by_their_own_address() -> TestResult {
        let body = "export function run() { const first = () => 1; const second = () => 2; return first() + second(); }\n";
        let (_directory, server) = edge_server(body).await?;
        let answer = read_edges_of(&server, "run").await?;
        let candidate = only_candidate(&answer, "run")?;
        let targets = calls(candidate)
            .into_iter()
            .map(|edge| edge.to.to_string())
            .collect::<std::collections::BTreeSet<_>>();
        let run = "rift://symbol/typescript/index#run";
        let expected = ["first", "second"].map(|name| format!("{run}/{name}"));
        assert_eq!(
            targets,
            std::collections::BTreeSet::from(expected),
            "{candidate:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn candidate_edges_keep_each_call() -> TestResult {
        let (_directory, server) = edge_server(
            "export function helper() { return 1; }\nexport function known() { return helper() + helper(); }\nexport function caller() { return known(); }\n",
        )
        .await?;
        let answer = read_edges_of(&server, "known").await?;
        let candidate = only_candidate(&answer, "known")?;
        let helper = calls(candidate)
            .into_iter()
            .filter(|edge| edge.to.as_str().ends_with("#helper"))
            .collect::<Vec<_>>();
        let [helper] = helper.as_slice() else {
            return Err(format!("one edge to helper: {candidate:#?}").into());
        };
        assert_eq!(helper.kind.0, "calls");
        assert_eq!(helper.kinds, [rift_protocol::read::EdgeKind::Calls]);
        assert_eq!(
            helper.providers,
            std::collections::BTreeSet::from([rift_protocol::read::EdgeProvider::Static])
        );
        assert_eq!(helper.entries.len(), 2, "two calls are two occurrences");
        assert!(
            helper
                .entries
                .iter()
                .all(|entry| entry.target_source.is_some())
        );
        assert!(helper.from_symbol.is_none());
        let caller = candidate
            .edges
            .iter()
            .find(|edge| {
                edge.from_symbol
                    .as_ref()
                    .is_some_and(|symbol| symbol.as_str().ends_with("#caller"))
            })
            .ok_or("incoming edge from caller")?;
        assert!(caller.to.as_str().ends_with("#known"));

        let absent = read_edges_of(&server, "known_absent").await?;
        assert!(
            matches!(
                absent.symbols.as_slice(),
                [rift_protocol::mcp_edges::SymbolEdgesResult { candidates, .. }]
                    if candidates.is_empty()
            ),
            "{absent:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn each_direction_lists_every_neighbour_and_an_unused_symbol_keeps_its_module()
    -> TestResult {
        use rift_protocol::read::TraversalDirection;
        use std::fmt::Write as _;

        let mut source = String::new();
        for index in 0..6 {
            writeln!(
                source,
                "export function leaf{index}() {{ return {index}; }}"
            )?;
        }
        source.push_str(
            "export function hub() { return leaf0() + leaf1() + leaf2() + leaf3() + leaf4() + leaf5(); }\n",
        );
        for index in 0..6 {
            writeln!(
                source,
                "export function caller{index}() {{ return hub(); }}"
            )?;
        }
        source.push_str("export function lonely() { return 0; }\n");
        let (_directory, server) = edge_server(&source).await?;
        for direction in [TraversalDirection::In, TraversalDirection::Out] {
            let params: EdgesRequest = serde_json::from_value(json!({
                "fqdn": "rift://symbol/typescript/index#hub", "direction": direction, "max_results": 100
            }))?;
            let answer = server.read_edges(params).await?.0;
            let candidate = only_candidate(&answer, "hub")?;
            assert_eq!(calls(candidate).len(), 6, "{candidate:#?}");
            for index in 0..6 {
                let neighbour = match direction {
                    TraversalDirection::In => format!("#caller{index}"),
                    TraversalDirection::Out => format!("#leaf{index}"),
                };
                assert!(
                    candidate.edges.iter().any(|edge| {
                        let end = match direction {
                            TraversalDirection::In => edge.from_symbol.as_ref(),
                            TraversalDirection::Out => Some(&edge.to),
                        };
                        end.is_some_and(|end| end.as_str().ends_with(&neighbour))
                    }),
                    "{candidate:#?}"
                );
            }
        }
        let lonely = read_edges_of(&server, "lonely").await?;
        let candidate = only_candidate(&lonely, "lonely")?;
        let owners = candidate
            .edges
            .iter()
            .map(|edge| edge.from_symbol.as_ref().map(ToString::to_string))
            .collect::<Vec<_>>();
        assert_eq!(
            owners,
            [Some("rift://symbol/typescript/index".to_owned())],
            "only its module reaches an unused symbol: {candidate:#?}"
        );
        assert_eq!(candidate.sources.len(), 1);
        Ok(())
    }

    /// Data files beside the code hold no calls and leave its occurrences published.
    #[tokio::test]
    async fn python_calls_publish_beside_a_pyproject_manifest() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("pyproject.toml"),
            "[project]\nname = \"beacon\"\nversion = \"1.0.0\"\n",
        )?;
        std::fs::write(
            directory.path().join("main.py"),
            "def helper():\n    return 1\n\ndef known():\n    return helper()\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let params: EdgesRequest =
            serde_json::from_value(json!({"fqdn": "rift://symbol/python/main#known"}))?;
        let answer = server.read_edges(params).await?.0;
        let candidate = only_candidate(&answer, "known")?;
        assert!(
            candidate
                .edges
                .iter()
                .any(|edge| edge.to.as_str().ends_with("#helper")),
            "{candidate:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn nested_calls_stay_distinct_and_module_scope_calls_belong_to_the_module() -> TestResult
    {
        let body = "export function f(x?: number) { return 1; }\nexport function g() { return f(f()); }\nf();\n";
        let (_directory, server) = edge_server(body).await?;
        let outgoing = read_edges_of(&server, "g").await?;
        let candidate = only_candidate(&outgoing, "g")?;
        let outgoing_calls = calls(candidate);
        let [edge] = outgoing_calls.as_slice() else {
            return Err(format!("one call edge to f: {candidate:#?}").into());
        };
        assert!(edge.to.as_str().ends_with("#f"));
        let ranges = edge
            .entries
            .iter()
            .map(|entry| entry.range.clone().ok_or("occurrence range"))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(ranges.len(), 2, "{edge:#?}");
        let outer = &body[usize::try_from(ranges[0].start)?..usize::try_from(ranges[0].end)?];
        let inner = &body[usize::try_from(ranges[1].start)?..usize::try_from(ranges[1].end)?];
        assert_eq!((outer, inner), ("f(f())", "f()"));
        let incoming = read_edges_of(&server, "f").await?;
        let candidate = only_candidate(&incoming, "f")?;
        let callers = calls(candidate)
            .iter()
            .map(|edge| {
                (
                    edge.from_symbol.as_ref().map(ToString::to_string),
                    edge.entries.len(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            callers,
            [
                (Some("rift://symbol/typescript/index".to_owned()), 1),
                (Some("rift://symbol/typescript/index#g".to_owned()), 2)
            ],
            "the module owns its module-scope call: {candidate:#?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn contributions_answer_one_entry_per_symbol_in_request_order() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "")?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function parse() { return 1; }\nexport function load() { return parse(); }\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let id = |name: &str| format!("rift://symbol/typescript/index#{name}");
        let one: SymbolsRequest = serde_json::from_value(json!({"fqdn":id("load")}))?;
        let listed: SymbolsRequest = serde_json::from_value(json!({"fqdn":[id("load")]}))?;
        assert_eq!(one, listed);
        let params: SymbolsRequest =
            serde_json::from_value(json!({"fqdn":[id("load"),id("absent"),id("parse")]}))?;
        let answer = server.read_symbols(params.clone()).await?.0;
        assert!(answer.is_valid_for_request(&params));
        let counts = answer
            .symbols
            .iter()
            .map(|entry| {
                let SymbolCandidatesResult { candidates, .. } = entry;
                candidates.len()
            })
            .collect::<Vec<_>>();
        assert_eq!(counts, [1, 0, 1]);
        Ok(())
    }

    /// The symbol steps of each flow `answer` lists, and whether it logged a walk warning.
    fn flow_steps(answer: &FlowsToolResult) -> TestResult<(Vec<Vec<String>>, bool)> {
        let FlowsToolResult::Flows {
            flows, warnings, ..
        } = answer
        else {
            return Err(format!("the walk must find a flow: {answer:#?}").into());
        };
        let steps = flows
            .iter()
            .map(|flow| {
                flow.steps
                    .iter()
                    .map(|step| step.symbol.as_str().to_owned())
                    .collect()
            })
            .collect();
        Ok((steps, warnings.is_empty()))
    }

    /// How many edge publications `read` builds.
    async fn publications_of<T>(read: impl std::future::Future<Output = T>) -> (T, usize) {
        let built = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let answer = super::PUBLICATIONS.scope(Arc::clone(&built), read).await;
        (answer, built.load(std::sync::atomic::Ordering::Relaxed))
    }

    const FAN: &str = "export function a() {}\nexport function b() {}\nexport function c() {}\nexport function hub() { a(); b(); c(); }\nexport function user() { hub(); }\n";

    #[tokio::test]
    async fn prepared_symbol_edges_wait_for_a_large_reservation() -> TestResult {
        let (_directory, server) = edge_server(FAN).await?;
        let _ = symbols_of(&server, "hub").await?;
        let held = server.lanes.memory.hold_large_operations().await;
        let mut read = Box::pin(symbols_of(&server, "hub"));
        tokio::select! {
            answer = &mut read => {
                answer?;
                return Err("prepared edges ran without a large reservation".into());
            },
            () = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
        }
        drop(held);
        assert!(read.await?.symbols[0].sources[0].edges.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn a_request_builds_one_publication_for_each_symbol_and_direction() -> TestResult {
        let (_directory, server) = edge_server(FAN).await?;
        let (shown, built) = publications_of(Box::pin(symbols_of(&server, "hub"))).await;
        let shown = shown?;
        assert_eq!(shown.symbols[0].sources.len(), 1, "{shown:#?}");
        assert!(shown.symbols[0].sources[0].edges.is_some(), "{shown:#?}");
        assert_eq!(built, 1, "one source reads both directions together");

        let params: rift_protocol::mcp_edges::EdgesParams = serde_json::from_value(json!({
            "symbol": ["rift://symbol/typescript/index#hub", "rift://symbol/typescript/index#a"],
        }))?;
        let request = params.request(None)?;
        let (answer, built) =
            publications_of(Box::pin(server.edges_answer(request, &params))).await;
        assert_eq!(answer?.symbols.len(), 2);
        assert_eq!(built, 4, "two symbols in two directions");
        Ok(())
    }

    /// A source in a language for which no edges are made has no edges in the answer, not a
    /// count of 0. The server log names the languages in one line, and no failed read.
    #[tokio::test]
    async fn a_language_without_edges_leaves_them_out_of_the_answer() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder().install()?;
        let (_directory, server) =
            edge_server_of("Cargo.toml", "", "[package]\nname = \"probe\"\n").await?;
        let params: rift_protocol::mcp_symbol::SymbolsParams =
            serde_json::from_value(json!({"symbol": "rift://symbol/toml/Cargo.toml#package"}))?;
        let request = params.request(None)?;
        let Json(reads) = Box::pin(server.read_symbols(request.clone())).await?;
        let mut result = rift_protocol::mcp_symbol::SymbolsResult::present(reads, &params);
        // A function that calls another one. The files of a project give C no addresses, so the
        // entry is written by hand.
        let mut function = result.symbols[0].clone();
        function.symbol = serde_json::from_value(json!("rift://symbol/c/main.c#main"))?;
        for source in &mut function.sources {
            source.source =
                serde_json::from_value(json!("rift://source?namespace=local&path=main.c"))?;
        }
        result.symbols.push(function);
        let _of_the_fixture = drain.queued_records();

        server
            .attach_source_edges(&mut result, &params, &request)
            .await?;

        for entry in &result.symbols {
            assert_eq!(entry.sources.len(), 1, "{entry:#?}");
            let source = serde_json::to_value(&entry.sources[0])?;
            assert_eq!(source.get("edges"), None, "{source}");
        }
        let records = drain.queued_records();
        let warnings = records
            .iter()
            .filter(|record| record.level() == "warn")
            .filter(|record| ["symbols", "read.edges"].contains(&record.operation()))
            .map(rift_tracing::LogRecord::message)
            .collect::<Vec<_>>();
        assert!(warnings.is_empty(), "{warnings:?}");
        let named = records
            .iter()
            .filter(|record| record.message() == "no edges are made for this language")
            .collect::<Vec<_>>();
        assert_eq!(named.len(), 1, "{named:?}");
        assert!(named[0].fields().contains("toml"), "{named:?}");
        Ok(())
    }

    /// Every source of an answer has the edges it has in an answer of its own, whatever order the
    /// reads end in. One that cannot be read refuses the answer.
    #[tokio::test]
    async fn the_sources_of_one_answer_have_their_own_edges() -> TestResult {
        let names = ["hub", "a", "user", "b", "c"];
        let addresses = names.map(|name| format!("rift://symbol/typescript/index#{name}"));
        let (_directory, server) = edge_server(FAN).await?;
        let mut expected = std::collections::BTreeMap::new();
        for address in &addresses {
            let alone = symbols_at(&server, address).await?;
            let edges = alone.symbols[0].sources[0].edges.clone();
            let edges = edges.ok_or("the edges of a source read alone")?;
            expected.insert(address.clone(), Some(edges));
        }
        assert_ne!(expected[&addresses[0]], expected[&addresses[1]]);
        let params: rift_protocol::mcp_symbol::SymbolsParams =
            serde_json::from_value(json!({"symbol": addresses}))?;
        let request = params.request(None)?;
        let Json(reads) = Box::pin(server.read_symbols(request.clone())).await?;
        let mut result = rift_protocol::mcp_symbol::SymbolsResult::present(reads, &params);
        server
            .attach_source_edges(&mut result, &params, &request)
            .await?;
        let shown = result
            .symbols
            .iter()
            .map(|entry| (entry.symbol.to_string(), entry.sources[0].edges.clone()))
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(shown, expected);

        let gone = json!("rift://source?namespace=local&path=gone.ts");
        result.symbols[2].sources[0].source = serde_json::from_value(gone)?;
        let refused = server
            .attach_source_edges(&mut result, &params, &request)
            .await;
        let Err(ToolFailure::Registered(failure, _)) = refused else {
            return Err("a source whose edges cannot be read refuses the answer".into());
        };
        let failure = failure.registered();
        assert_eq!(failure.slug(), errors::server::read_selection::SLUG);
        assert!(failure.message().contains("gone.ts"), "{failure}");
        Ok(())
    }

    /// A read that fails while the edges are read refuses the answer with its own error: the
    /// symbols without their edges would read as symbols that have none.
    #[tokio::test]
    async fn an_answer_whose_edges_fail_is_refused() -> TestResult {
        let (_directory, server) = edge_server(FAN).await?;
        let params: rift_protocol::mcp_symbol::SymbolsParams = serde_json::from_value(json!({
            "symbol": "rift://symbol/typescript/index#hub"
        }))?;
        let request = params.request(None)?;
        let Json(reads) = Box::pin(server.read_symbols(request.clone())).await?;
        let mut result = rift_protocol::mcp_symbol::SymbolsResult::present(reads, &params);
        server.lanes.read.operations.close();
        let refused = server
            .attach_source_edges(&mut result, &params, &request)
            .await;
        let Err(ToolFailure::Registered(failure, _)) = refused else {
            return Err(format!("an answer without its edges: {result:#?}").into());
        };
        assert_eq!(failure.registered().slug(), errors::server::read_task::SLUG);

        let hub = SymbolAddress::parse("rift://symbol/typescript/index#hub")?;
        let places = server.local_sources_of((None, None), &[hub]).await;
        let Err(ToolFailure::Registered(failure, _)) = places else {
            return Err("places that could not be read".into());
        };
        assert_eq!(failure.registered().slug(), errors::server::read_task::SLUG);
        Ok(())
    }

    /// Whichever read of the tool fails, the text, the edges or the places they reach, the tool
    /// answers an error. It never shows fewer edges than a call without a failure.
    #[tokio::test]
    async fn the_tool_shows_every_edge_or_an_error() -> TestResult {
        use crate::parameters::Parameters;
        let (_directory, mut server) = edge_server(FAN).await?;
        let params: rift_protocol::mcp_symbol::SymbolsParams = serde_json::from_value(json!({
            "symbol": "rift://symbol/typescript/index#hub"
        }))?;
        let ask = Parameters(params.clone());
        let whole = server.symbols(ask, rmcp::model::Extensions::new());
        let Json(whole) = Box::pin(whole).await?;
        assert!(whole.symbols[0].sources[0].edges.is_some(), "{whole:#?}");
        // The call gets `reads` reads of the one worker, and every later one fails.
        for reads in 0..32 {
            server.lanes = WorkerLanes::isolated(1);
            let workers = Arc::clone(&server.lanes.read.operations);
            let mut held = Arc::clone(&workers).acquire_owned().await?;
            let asked = server.clone();
            let ask = Parameters(params.clone());
            let call = tokio::spawn(async move {
                Box::pin(asked.symbols(ask, rmcp::model::Extensions::new())).await
            });
            let waits = async || {
                while server.lanes.gate.read_waits() == 0 && !call.is_finished() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            for _ in 0..reads {
                waits().await;
                // The waiting read gets the worker first, then this test again.
                drop(held);
                held = Arc::clone(&workers).acquire_owned().await?;
            }
            waits().await;
            workers.close();
            drop(held);
            if let Ok(Json(answer)) = call.await? {
                assert_eq!(answer.symbols, whole.symbols, "after {reads} reads");
                assert!(reads >= 3, "text, edges and places: {reads}");
                return Ok(());
            }
        }
        Err("the call ends within 32 reads".into())
    }

    /// The first source of an answer is read before the others, which are then read three at a
    /// time.
    #[tokio::test]
    async fn the_sources_after_the_first_are_read_at_once() -> TestResult {
        let (_directory, mut server) = edge_server(FAN).await?;
        server.lanes = WorkerLanes::isolated(4);
        let names = ["hub", "a", "user", "b", "c"];
        let addresses = names.map(|name| format!("rift://symbol/typescript/index#{name}"));
        let params: rift_protocol::mcp_symbol::SymbolsParams =
            serde_json::from_value(json!({"symbol": addresses}))?;
        let request = params.request(None)?;
        let answer = server
            .under_one_deadline(Box::pin(async {
                let Json(reads) = Box::pin(server.read_symbols(request.clone())).await?;
                let mut result = rift_protocol::mcp_symbol::SymbolsResult::present(reads, &params);
                let workers = Arc::clone(&server.lanes.read.operations);
                let _busy = Arc::clone(&workers).acquire_many_owned(3).await?;
                let last = workers.acquire_owned().await?;
                let waiting = || server.lanes.gate.read_waits();
                let edges = server.attach_source_edges(&mut result, &params, &request);
                let mut edges = Box::pin(edges);
                crate::server::tests::waits_after(
                    edges.as_mut(),
                    || waiting() > 0,
                    "the first source waits for a worker",
                )
                .await;
                assert_eq!(waiting(), 1, "the other sources wait for the first");
                drop(last);
                crate::server::tests::waits_after(
                    edges.as_mut(),
                    || waiting() >= 2,
                    "two sources wait while a third is read",
                )
                .await;
                edges.await?;
                TestResult::Ok(result)
            }))
            .await?;
        for entry in &answer.symbols {
            assert!(entry.sources[0].edges.is_some(), "{entry:#?}");
        }
        Ok(())
    }

    /// `edges` is refused at its deadline and not when its running read ends, while the edges
    /// of `symbols` are read to their end.
    #[tokio::test]
    async fn an_edges_answer_is_refused_at_its_deadline() -> TestResult {
        let (_directory, server) =
            edge_server("export function known() {}\nexport function caller() { known(); }\n")
                .await?;
        let params: EdgesRequest = serde_json::from_value(json!({
            "fqdn": "rift://symbol/typescript/index#known",
            "direction": "in",
        }))?;
        let resolved = server
            .published_workspace(
                crate::server::wire::ErrorPhase::Read,
                server.request_deadline().await,
                crate::server::StoreRead::Unread,
            )
            .await?;
        let soon = || crate::server::RequestDeadline::starting(Duration::from_millis(100));
        // Every worker is busy, so a read that is asked for waits.
        let workers = u32::try_from(server.lanes.read.rayon_pool.current_num_threads())?;
        let busy = || Arc::clone(&server.lanes.read.operations).acquire_many_owned(workers);

        let held = busy().await?;
        let read = server.edge_evidence(resolved.clone(), &params, EdgeCut::Every, soon());
        let (evidence, ()) = tokio::join!(Box::pin(read), async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            drop(held);
        });
        let evidence = evidence?;

        let _held = busy().await?;
        let answer = EdgeCut::Answer;
        let publications = server.edge_evidence(resolved, &params, answer, soon());
        let pages = server.evident_edges(&evidence, params.clone(), answer, soon());
        let working = answer.read_by(soon(), std::future::pending::<()>());
        let refusals = async { tokio::join!(Box::pin(publications), Box::pin(pages), working) };
        let limit = Duration::from_secs(10);
        let (publications, pages, working) = tokio::time::timeout(limit, refusals).await?;
        let queued = "cannot complete edges now: detail waiting for a free worker did not finish within 100ms";
        let unfinished = "reading the edges did not finish within 100ms";
        for (refused, expected) in [
            (publications.err(), queued),
            (pages.err(), queued),
            (working.err(), unfinished),
        ] {
            let refused = format!("{:?}", refused.ok_or("a refusal at the deadline")?);
            assert!(refused.contains(expected), "{refused}");
        }
        Ok(())
    }

    /// A source with many edges shows its first ones and the count of all of them, the same
    /// edges the read of `edges` holds.
    #[tokio::test]
    async fn a_source_counts_every_edge() -> TestResult {
        use std::fmt::Write as _;
        const CALLERS: usize = 80;
        let mut body = "export function hub() {}\n".to_owned();
        for index in 0..CALLERS {
            writeln!(body, "export function caller{index}() {{ hub(); }}")?;
        }
        let (_directory, server) = edge_server(&body).await?;
        let read = || -> TestResult<EdgesRequest> {
            Ok(serde_json::from_value(json!({
                "fqdn": "rift://symbol/typescript/index#hub",
                "direction": "in",
                "max_results": 1,
            }))?)
        };
        let edges = |read: &EdgesResult| {
            read.symbols[0].candidates[0]
                .edges
                .iter()
                .flat_map(|edge| {
                    edge.entries.iter().map(|entry| {
                        let from = edge.from_symbol.as_ref().map(ToString::to_string);
                        let range = entry.range.as_ref().map(|range| (range.start, range.end));
                        (edge.kind.0.clone(), from, range)
                    })
                })
                .collect::<Vec<_>>()
        };
        let Json(answer) = server.read_edges(read()?).await?;
        assert_eq!(answer.symbols[0].next_cursor, None);
        let gathered = edges(&answer)
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        assert!(gathered.len() >= CALLERS, "{gathered:?}");
        let Json(whole) = server
            .read_edges_cut(read()?, &mut None, super::EdgeCut::Every)
            .await?;
        assert_eq!(whole.symbols[0].next_cursor, None);
        assert_eq!(
            edges(&whole)
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
            gathered
        );

        let shown = symbols_of(&server, "hub").await?;
        let incoming = &shown.symbols[0].sources[0]
            .edges
            .as_ref()
            .ok_or("edges")?
            .incoming;
        assert_eq!(incoming.items.len(), 5, "{incoming:#?}");
        let distinct = gathered
            .iter()
            .map(|(kind, from, _)| (kind, from))
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(incoming.total, u64::try_from(distinct.len())?);
        Ok(())
    }

    /// A symbol with more edges than one read of a release holds is read at once in the
    /// project: each further read would turn all its uses into edges again.
    #[tokio::test]
    async fn an_answer_turns_the_uses_of_a_symbol_into_edges_once() -> TestResult {
        use std::fmt::Write as _;
        let callers = rift_protocol::symbol_read::SYMBOL_MAX_RESULTS + 1;
        let mut body = "export function hub() {}\n".to_owned();
        for index in 0..callers {
            writeln!(body, "export function caller{index}() {{ hub(); }}")?;
        }
        let (_directory, server) = edge_server(&body).await?;
        let params = json!({
            "symbol": "rift://symbol/typescript/index#hub",
            "direction": "in",
            "max_results": 1,
        });
        let projected = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let answer = Box::pin(edges_of_one(&server, params));
        let answer = super::PROJECTIONS
            .scope(Arc::clone(&projected), answer)
            .await?;
        let incoming = answer.edges.incoming.ok_or("the edges that reach it")?;
        assert!(incoming.total >= callers, "{}", incoming.total);
        assert_eq!(projected.load(std::sync::atomic::Ordering::Relaxed), 1);
        Ok(())
    }

    #[tokio::test]
    async fn every_symbol_of_a_list_counts_its_library_targets() -> TestResult {
        let directory = tempfile::tempdir()?;
        std::fs::write(
            directory.path().join("rift.toml"),
            format!(
                "{}[global]\nenabled = false\n",
                crate::server::HERMETIC_TABLES
            ),
        )?;
        std::fs::write(
            directory.path().join("index.ts"),
            "import { readFileSync } from 'node:fs';\nexport function plain() {}\nexport function reader() { return readFileSync('a'); }\n",
        )?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let mut library = Vec::new();
        for names in [vec!["reader"], vec!["plain", "reader"]] {
            let fqdn = names
                .iter()
                .map(|name| format!("rift://symbol/typescript/index#{name}"))
                .collect::<Vec<_>>();
            let params: EdgesRequest =
                serde_json::from_value(json!({ "fqdn": fqdn, "direction": "out" }))?;
            library.push(server.read_edges(params).await?.0.library);
        }
        assert_eq!(library[0].len(), 1, "{library:#?}");
        assert_eq!(library[0], library[1]);
        Ok(())
    }

    /// The edges of the one symbol `params` name.
    async fn edges_of_one(
        server: &RiftMcp,
        params: serde_json::Value,
    ) -> TestResult<rift_protocol::mcp_edges::SymbolEdges> {
        let params: rift_protocol::mcp_edges::EdgesParams = serde_json::from_value(params)?;
        let mut answer = Box::pin(server.edges_answer(params.request(None)?, &params)).await?;
        Ok(answer.symbols.remove(0))
    }

    /// The library symbol that `caller` calls.
    async fn called_by(server: &RiftMcp, caller: &str) -> TestResult<SymbolAddress> {
        let read = edges_of_one(server, json!({"symbol": caller, "direction": "out"})).await?;
        let outgoing = read.edges.outgoing.ok_or("the edges that leave it")?;
        let call = outgoing.items.iter().find(|edge| edge.kind == "calls");
        Ok(call.ok_or("a call")?.symbol.clone())
    }

    /// A symbol of a library the project calls has its callers, with their place and in pages.
    #[tokio::test]
    async fn the_edges_of_a_library_symbol_are_its_uses_in_the_project() -> TestResult {
        for (file, module, dependency, body) in [
            (
                "app.py",
                "rift://symbol/python/app",
                None,
                "import json\ndef first(text):\n    return json.dumps(text)\n\
                 def second(text):\n    return json.dumps(text)\n",
            ),
            (
                "index.ts",
                "rift://symbol/typescript/index",
                Some("lodash"),
                "import { chunk } from 'lodash';\nexport function first() { return chunk([]); }\n\n\
                 export function second() { return chunk([]); }\n",
            ),
        ] {
            let off = "[global]\nenabled = false\n";
            let (_directory, server) =
                edge_server_with_dependency(file, off, body, dependency).await?;
            let called = called_by(&server, &format!("{module}#first")).await?;
            for (page, name, line) in [(1, "first", 2), (2, "second", 4)] {
                let params = json!({
                    "symbol": called,
                    "direction": "in",
                    "max_results": 1,
                    "page": page,
                });
                let read = edges_of_one(&server, params).await?;
                assert!(read.undeclared, "{read:#?}");
                assert!(read.page == page && read.pages >= 2, "{read:#?}");
                let incoming = read.edges.incoming.ok_or("the edges that reach it")?;
                let [edge] = incoming.items.as_slice() else {
                    return Err(format!("one caller: {incoming:#?}").into());
                };
                assert_eq!(edge.kind, "calls");
                assert_eq!(edge.symbol.as_str(), format!("{module}#{name}"));
                assert_eq!(edge.path.as_deref(), Some(file));
                assert_eq!(edge.line, Some(line), "{edge:#?}");
            }
            let read = edges_of_one(&server, json!({"symbol": called})).await?;
            assert!(read.undeclared, "{read:#?}");
            assert!(read.closest.is_none(), "{read:#?}");
            assert_eq!(
                read.library.as_ref().map(|library| library.name.as_str()),
                dependency,
                "{read:#?}"
            );
            let outgoing = read.edges.outgoing.ok_or("the edges that leave it")?;
            assert_eq!(outgoing.total, 0, "{outgoing:#?}");
        }
        Ok(())
    }

    /// The answer of the global index changes no row of a library symbol, and the address of
    /// the declaration it names has the same uses as the name the project writes.
    #[tokio::test]
    async fn a_named_declaration_keeps_the_uses_of_the_written_name() -> TestResult {
        let (_directory, server) = edge_server_of(
            "app.py",
            "[global]\nenabled = false\n",
            "import json\ndef load(text):\n    return json.dumps(text)\n",
        )
        .await?;
        let written = called_by(&server, "rift://symbol/python/app#load").await?;
        let incoming = |symbol: &SymbolAddress| json!({"symbol": symbol, "direction": "in"});
        let before = edges_of_one(&server, incoming(&written)).await?;
        assert!(before.undeclared, "{before:#?}");
        let release = rift_protocol::revision::Revision::parse("pkg:stdlib/cpython@3.12.9")?;
        let declared = SymbolAddress::parse("rift://symbol/python/json/writer#dumps")?;
        let target = crate::global::answers::StandardTarget {
            asked: written.clone(),
            id: declared.clone(),
            source: rift_protocol::identity::SourceAddress::parse(
                "rift://source?namespace=stdlib&runtime=cpython&revision=3.12.9&path=json/writer.py",
            )?,
            line: None,
            revision: release.clone(),
            registry: None,
        };
        server.global.with_standard_answers(|answers| {
            answers.accept(0, (written.clone(), release, None), target);
        });
        let after = edges_of_one(&server, incoming(&written)).await?;
        assert_eq!(after, before);
        let named = edges_of_one(&server, incoming(&declared)).await?;
        assert!(named.undeclared, "{named:#?}");
        assert_eq!(named.edges, before.edges);
        Ok(())
    }

    #[tokio::test]
    async fn a_list_with_a_missing_symbol_answers_the_others() -> TestResult {
        let (_directory, server) = edge_server(
            "export function leaf() { return 1; }\nexport function main() { return leaf(); }\n",
        )
        .await?;
        let list = json!([
            "rift://symbol/typescript/index#mainn",
            "rift://symbol/typescript/index#leaf"
        ]);
        let params: rift_protocol::mcp_symbol::SymbolsParams =
            serde_json::from_value(json!({ "symbol": list }))?;
        let Json(reads) = Box::pin(server.read_symbols(params.request(None)?)).await?;
        let result = rift_protocol::mcp_symbol::SymbolsResult::present(reads, &params);
        let [missing, found] = result.symbols.as_slice() else {
            return Err(format!("two answers: {result:#?}").into());
        };
        assert!(missing.sources.is_empty(), "{missing:#?}");
        assert_eq!(
            missing
                .closest
                .as_deref()
                .and_then(<[_]>::first)
                .map(SymbolAddress::as_str),
            Some("rift://symbol/typescript/index#main"),
            "{missing:#?}"
        );
        assert_eq!(found.sources.len(), 1, "{found:#?}");
        let params: rift_protocol::mcp_edges::EdgesParams =
            serde_json::from_value(json!({ "symbol": list }))?;
        let request = params.request(None)?;
        let edges = server.edges_answer(request, &params).await?;
        let [missing, found] = edges.symbols.as_slice() else {
            return Err(format!("two edge answers: {edges:#?}").into());
        };
        assert_eq!(
            missing
                .closest
                .as_deref()
                .and_then(<[_]>::first)
                .map(SymbolAddress::as_str),
            Some("rift://symbol/typescript/index#main"),
            "{missing:#?}"
        );
        assert!(found.closest.is_none(), "{found:#?}");
        let text = crate::output::resource_text(&edges).map_err(|error| error.to_string())?;
        assert!(
            text.starts_with("rift://symbol/typescript/index#mainn does not exist. Closest:\n")
                && text.contains("\nrift://symbol/typescript/index#main\n"),
            "{text}"
        );
        Ok(())
    }

    /// A misspelled module names no served module, so `symbols` answers the nearest names of the
    /// language, while `flows` names closest symbols of the same module alone.
    #[tokio::test]
    async fn a_misspelled_module_has_closest_symbols_in_symbols_alone() -> TestResult {
        let (_directory, server) = edge_server("export function main() { return 1; }\n").await?;
        let requested = "rift://symbol/typescript/indx#main";
        let params: rift_protocol::mcp_symbol::SymbolsParams =
            serde_json::from_value(json!({ "symbol": requested }))?;
        let Json(reads) = Box::pin(server.read_symbols(params.request(None)?)).await?;
        let result = rift_protocol::mcp_symbol::SymbolsResult::present(reads, &params);
        let [missing] = result.symbols.as_slice() else {
            return Err(format!("one answer: {result:#?}").into());
        };
        assert_eq!(
            missing
                .closest
                .as_deref()
                .and_then(<[_]>::first)
                .map(SymbolAddress::as_str),
            Some("rift://symbol/typescript/index#main"),
            "{missing:#?}"
        );
        let params = serde_json::from_value(json!({
            "from": requested,
            "to": "rift://symbol/typescript/index#main"
        }))?;
        let ToolFailure::Registered(error, _) = server
            .read_flows(params)
            .await
            .err()
            .ok_or("missing symbol fails")?
        else {
            return Err("registered read failure".into());
        };
        let message = error.registered().message();
        assert!(
            message.ends_with(&format!("{requested} does not exist")),
            "{message}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_edges_request_that_spent_its_deadline_fails_with_the_typed_failure() -> TestResult {
        let (_directory, server) = edge_server(
            "export function leaf() { return 1; }\nexport function main() { return leaf(); }\n",
        )
        .await?;
        let params: rift_protocol::mcp_edges::EdgesParams = serde_json::from_value(json!({
            "symbol": "rift://symbol/typescript/index#leaf"
        }))?;
        let request = params.request(None)?;
        let spent = crate::server::RequestDeadline::starting(Duration::ZERO);
        let answer = crate::server::LIST_DEADLINE
            .scope(spent, server.edges_answer(request, &params))
            .await;
        let Err(ToolFailure::Registered(failure, _)) = answer else {
            return Err("a spent deadline must fail the request".into());
        };
        assert_eq!(
            failure.registered().slug(),
            errors::server::read_unavailable::SLUG
        );
        Ok(())
    }

    /// A flow still needs a worker for its uses even when no language engine runs.
    #[tokio::test]
    async fn a_spent_deadline_keeps_a_flow_that_asks_no_engine() -> TestResult {
        let (_directory, server) = edge_server(
            "export function leaf() { return 1; }\nexport function main() { return leaf(); }\n",
        )
        .await?;
        let symbols: rift_protocol::mcp_symbol::SymbolsParams = serde_json::from_value(json!({
            "symbol": "rift://symbol/typescript/index#main",
        }))?;
        let request = symbols.request(None)?;
        let params: FlowsToolParams = serde_json::from_value(json!({
            "from": "rift://symbol/typescript/index#main",
            "to": "rift://symbol/typescript/index#leaf"
        }))?;
        let Json(in_time) = server.read_flows(params.clone()).await?;
        assert!(!flow_steps(&in_time)?.0.is_empty(), "{in_time:#?}");
        let reads = crate::server::AnswerReads::default();
        let late = crate::server::ANSWER_READS
            .scope(reads, async {
                // The publication arrived before the deadline ended.
                Box::pin(server.read_symbols(request)).await?;
                let spent = crate::server::RequestDeadline::starting(Duration::ZERO);
                let flows = Box::pin(server.flows_over_one_publication(params));
                crate::server::LIST_DEADLINE.scope(spent, flows).await
            })
            .await;
        let Err(crate::server::ToolFailure::Registered(error, _)) = late else {
            return Err("a spent deadline must refuse the flow read".into());
        };
        assert_eq!(
            error.registered().slug(),
            errors::server::read_unavailable::SLUG
        );
        assert!(
            error
                .registered()
                .to_string()
                .contains("the request deadline elapsed")
        );
        Ok(())
    }

    /// The outside targets of the uses that were not read stay without a name, so a walk after
    /// them could answer that no flow leads there.
    #[tokio::test]
    async fn a_flow_to_a_package_refuses_when_its_uses_are_not_all_read_in_time() -> TestResult {
        let body = format!(
            "import {{ tool }} from 'ext';\nexport function main() {{ {}}}\n",
            "tool(); ".repeat(1_100)
        );
        let (_directory, server) =
            edge_server_with_dependency("index.ts", "", &body, Some("ext")).await?;
        let params: FlowsToolParams = serde_json::from_value(json!({
            "from": "rift://symbol/typescript/index#main",
            "to": "rift://symbol/typescript/ext#tool"
        }))?;
        let resolved = server
            .published_workspace(
                crate::server::wire::ErrorPhase::Read,
                server.request_deadline().await,
                crate::server::StoreRead::Unread,
            )
            .await?;
        let claims = ProviderClaims::default();
        let now = tokio::time::Instant::now();
        let refusal = server
            .standard_targets_of_flows(
                &resolved,
                &params,
                &claims,
                now,
                None,
                rift_provider::traversal::FlowBudget::default(),
            )
            .await
            .err()
            .ok_or("the uses of `main` are not read")?;
        assert_eq!(refusal.slug(), errors::server::read_flows_bound::SLUG);
        Ok(())
    }

    #[tokio::test]
    async fn missing_flow_symbol_names_closest_symbols() -> TestResult {
        let (_directory, server) = edge_server(
            "export function leaf() { return 1; }\nexport function main() { return leaf(); }\n",
        )
        .await?;
        let params = serde_json::from_value(json!({
            "from": "rift://symbol/typescript/index#mainn",
            "to": "rift://symbol/typescript/index#leaf"
        }))?;
        let ToolFailure::Registered(error, _) = server
            .read_flows(params)
            .await
            .err()
            .ok_or("missing symbol fails")?
        else {
            return Err("registered read failure".into());
        };
        assert_eq!(error.wire_code(), "resource_not_found");
        assert!(error.registered().message().contains("rift://symbol/typescript/index#mainn does not exist. Closest:\n  rift://symbol/typescript/index#main"), "{error}");
        Ok(())
    }

    #[tokio::test]
    async fn a_missing_flow_symbol_names_its_argument_and_the_whole_closest_symbol() -> TestResult {
        let long = "a".repeat(250);
        let (_directory, server) = edge_server(&format!(
            "export function leaf() {{ return 1; }}\nexport function {long}() {{ return leaf(); }}\n"
        ))
        .await?;
        let leaf = "rift://symbol/typescript/index#leaf".to_owned();
        let closest = format!("rift://symbol/typescript/index#{long}");
        let missing = format!("{closest}n");
        for (argument, from, to) in [("from", &missing, &leaf), ("to", &leaf, &missing)] {
            let params = serde_json::from_value(json!({"from": from, "to": to}))?;
            let ToolFailure::Registered(error, _) = server
                .read_flows(params)
                .await
                .err()
                .ok_or("missing symbol fails")?
            else {
                return Err("registered read failure".into());
            };
            let expected = format!(
                "`{argument}` {}... does not exist. Closest:\n  {closest}",
                &missing[..200]
            );
            let message = error.registered().message();
            assert!(message.contains(&expected), "{message}");
        }
        let params = serde_json::from_value(json!({
            "from": leaf,
            "to": "rift://source?namespace=local&path=indx.ts"
        }))?;
        let ToolFailure::Registered(error, _) = server
            .read_flows(params)
            .await
            .err()
            .ok_or("missing source fails")?
        else {
            return Err("registered read failure".into());
        };
        let message = error.registered().message();
        assert!(message.contains("`to` rift://source?"), "{message}");
        Ok(())
    }

    #[tokio::test]
    async fn package_flow_page_past_the_bound_names_the_largest_page() -> TestResult {
        let (_directory, server) = edge_server("export function main() {}\n").await?;
        for page in [0_u64, 1 << 40] {
            let params = serde_json::from_value::<rift_protocol::mcp_flows::FlowsParams>(json!({
                "context": "package=pkg:cargo/demo@1.0.0",
                "from": "rift://symbol/typescript/index#main",
                "to": "rift://symbol/typescript/index#main",
                "page": page,
                "max_results": 5
            }))?
            .request(None)?;
            assert!(!params.context.is_local());
            let ToolFailure::Registered(error, _) = server
                .read_flows(params)
                .await
                .err()
                .ok_or("package flow page fails")?
            else {
                return Err("registered page failure".into());
            };
            assert!(
                error.registered().message().contains(&format!(
                    "expected a page from 1 to 205 for max_results 5, received {page}"
                )),
                "{error}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn flow_bound_names_the_argument_to_lower() -> TestResult {
        let (_directory, server) = edge_server("export function main() {}\n").await?;
        let params = serde_json::from_value(json!({
            "from": "rift://symbol/typescript/index#main",
            "to": "rift://symbol/typescript/index#main",
            "max_results": 33
        }))?;
        let ToolFailure::Registered(error, _) = server
            .read_flows(params)
            .await
            .err()
            .ok_or("flow bound fails")?
        else {
            return Err("registered bound failure".into());
        };
        assert_eq!(error.wire_code(), "limit_exceeded");
        assert_eq!(
            error.registered().to_string(),
            "max_results 33 is above the limit 32; \
             lower `max_results` to 32 or less and resend the request"
        );
        Ok(())
    }

    #[tokio::test]
    async fn python_flows_join_calls_across_source_files() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "[global]\nenabled = false\n")?;
        std::fs::write(
            directory.path().join("pyproject.toml"),
            "[build-system]\nrequires=['setuptools==80.9.0']\nbuild-backend='setuptools.build_meta'\n[tool.setuptools]\npy-modules=['callee','caller']\n",
        )?;
        std::fs::write(
            directory.path().join("callee.py"),
            "def callee() -> int:\n    return 1\n",
        )?;
        std::fs::write(
            directory.path().join("caller.py"),
            "from callee import callee\n\ndef caller() -> int:\n    return callee()\n",
        )?;
        rift_history::fixture::init(directory.path());
        rift_history::fixture::commit_all(directory.path(), "call across modules");
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let mut request = json!({
            "from": "rift://symbol/python/caller#caller",
            "to": "rift://symbol/python/callee#callee"
        });
        for revision in [None, Some("main")] {
            if let Some(revision) = revision {
                request["revision"] = json!(revision);
            }
            let Json(answer) = server
                .read_flows(serde_json::from_value(request.clone())?)
                .await?;
            let (steps, _) = flow_steps(&answer)?;
            assert_eq!(
                steps,
                [vec![
                    "rift://symbol/python/caller#caller".to_owned(),
                    "rift://symbol/python/callee#callee".to_owned(),
                ]],
                "{revision:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn flows_lead_from_the_first_caller_to_the_last_callee() -> TestResult {
        let (_directory, server) = edge_server(
            "export function parse() { return 1; }\nexport function load() { return parse(); }\nexport function main() { return load(); }\n",
        )
        .await?;
        let id = |name: &str| format!("rift://symbol/typescript/index#{name}");
        let params: FlowsToolParams =
            serde_json::from_value(json!({"from": id("main"), "to": id("parse")}))?;
        let Json(answer) = server.read_flows(params.clone()).await?;
        let (steps, complete) = flow_steps(&answer)?;
        assert!(!steps.is_empty());
        assert!(
            steps
                .iter()
                .all(|steps| *steps == vec![id("main"), id("load"), id("parse")])
        );
        assert!(complete, "{answer:#?}");
        let reversed: FlowsToolParams =
            serde_json::from_value(json!({"from": id("parse"), "to": id("main")}))?;
        let Json(answer) = server.read_flows(reversed).await?;
        assert!(matches!(
            answer,
            FlowsToolResult::Flows {
                total: Some(0),
                pages: Some(0),
                ..
            }
        ));
        Ok(())
    }

    #[tokio::test]
    async fn flow_pages_continue_over_the_same_publication() -> TestResult {
        let (_directory, server) = edge_server(
            "export function leaf() { return 1; }\nexport function a() { return leaf(); }\nexport function b() { return leaf(); }\nexport function main() { a(); b(); }\n",
        ).await?;
        let mut params: FlowsToolParams = serde_json::from_value(json!({
            "from": "rift://symbol/typescript/index#main", "to": "rift://symbol/typescript/index#leaf", "max_results": 32
        }))?;
        let Json(full) = server.read_flows(params.clone()).await?;
        let FlowsToolResult::Flows {
            flows: full,
            total: Some(total),
            pages: Some(pages),
            ..
        } = full
        else {
            return Err("full flow set".into());
        };
        assert_eq!((total, pages), (u64::try_from(full.len())?, 1));
        assert!(total < params.max_results);
        assert!(!full.is_empty());
        for size in [1, 2] {
            params.max_results = size;
            let mut collected = Vec::new();
            for page in 1..=total.div_ceil(size) {
                params.page = page;
                let Json(answer) = server.read_flows(params.clone()).await?;
                let FlowsToolResult::Flows {
                    flows,
                    total: Some(counted),
                    pages: Some(pages),
                    ..
                } = answer
                else {
                    return Err("flow page continues".into());
                };
                assert_eq!((counted, pages), (total, total.div_ceil(size)));
                assert!(u64::try_from(flows.len())? <= size);
                assert!(flows.iter().all(|flow| !collected.contains(flow)));
                let end = collected.len() + flows.len();
                assert_eq!(flows, full[collected.len()..end]);
                collected.extend(flows);
            }
            assert_eq!(collected, full);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_source_endpoint_selects_only_an_exact_contribution() -> TestResult {
        let body =
            "export function leaf() { return 1; }\nexport function main() { return leaf(); }\n";
        let (_directory, server) = edge_server(body).await?;
        let edges = read_edges_of(&server, "main").await?;
        let source = only_candidate(&edges, "main")?
            .sources
            .first()
            .ok_or("main has a source")?
            .clone();
        let leaf = json!({"fqdn": "rift://symbol/typescript/index#leaf"});
        let params: FlowsToolParams =
            serde_json::from_value(json!({"from": source.to_string(), "to": leaf}))?;
        let Json(answer) = server.read_flows(params).await?;
        let (steps, _) = flow_steps(&answer)?;
        assert!(!steps.is_empty(), "{answer:#?}");
        assert!(
            steps.iter().all(|steps| *steps
                == vec![
                    "rift://symbol/typescript/index#main",
                    "rift://symbol/typescript/index#leaf"
                ]),
            "{answer:#?}"
        );
        let call = body.find("return leaf()").ok_or("the call")?;
        let scope = format!(
            "rift://source?namespace=local&path=index.ts#{call}-{}",
            call + "return leaf()".len()
        );
        let file = "rift://source?namespace=local&path=index.ts";
        for part in [scope.as_str(), file] {
            let inexact: FlowsToolParams =
                serde_json::from_value(json!({"from": part, "to": leaf}))?;
            let failure = server
                .read_flows(inexact)
                .await
                .err()
                .ok_or("flow selection fails")?;
            assert!(
                matches!(failure, ToolFailure::Registered(ref error, _) if error.wire_code() == "resource_not_found"
                    && error.registered().message().contains("path=index.ts")
                    && error.registered().message().contains(" is not the exact source of a declaration"))
            );
        }
        let misspelled: FlowsToolParams = serde_json::from_value(json!({
            "from": "rift://source?namespace=local&path=indx.ts",
            "to": leaf
        }))?;
        let failure = server
            .read_flows(misspelled)
            .await
            .err()
            .ok_or("flow selection fails")?;
        assert!(
            matches!(failure, ToolFailure::Registered(ref error, _) if error.wire_code() == "resource_not_found"
                && error.registered().message().contains("does not exist. Closest:")
                && error.registered().message().contains("path=index.ts"))
        );
        let leaf_source = only_candidate(&read_edges_of(&server, "leaf").await?, "leaf")?
            .sources
            .first()
            .ok_or("leaf has a source")?
            .to_string();
        let conflicting: FlowsToolParams = serde_json::from_value(json!({
            "from": {"fqdn": "rift://symbol/typescript/index#main", "source": leaf_source},
            "to": leaf
        }))?;
        let failure = server
            .read_flows(conflicting)
            .await
            .err()
            .ok_or("flow selection fails")?;
        assert!(
            matches!(failure, ToolFailure::Registered(ref error, _) if error.wire_code() == "invalid_request" && error.registered().message().contains(leaf_source.as_str()))
        );
        let unknown: FlowsToolParams = serde_json::from_value(json!({
            "from": "rift://source?namespace=local&path=missing.ts#0-4",
            "to": "rift://symbol/typescript/index#leaf"
        }))?;
        let failure = server
            .read_flows(unknown)
            .await
            .err()
            .ok_or("flow selection fails")?;
        assert!(
            matches!(failure, ToolFailure::Registered(ref error, _) if error.wire_code() == "resource_not_found")
        );
        let absent: FlowsToolParams = serde_json::from_value(json!({
            "from": "rift://symbol/typescript/index#main",
            "to": "rift://symbol/typescript/index#absent"
        }))?;
        let failure = server
            .read_flows(absent)
            .await
            .err()
            .ok_or("flow selection fails")?;
        assert!(
            matches!(failure, ToolFailure::Registered(ref error, _) if error.wire_code() == "resource_not_found")
        );
        Ok(())
    }

    #[tokio::test]
    async fn flows_during_preparation_fail_once_the_readiness_timeout_ends() -> TestResult {
        let (_directory, server) = edge_server(
            "export function leaf() { return 1; }\nexport function caller() { return leaf(); }\n",
        )
        .await?;
        let params: FlowsToolParams = serde_json::from_value(json!({
            "from": "rift://symbol/typescript/index#caller",
            "to": "rift://symbol/typescript/index#leaf"
        }))?;
        assert!(
            !flow_steps(&server.read_flows(params.clone()).await?.0)?
                .0
                .is_empty()
        );
        server.publish_preparing_fixture().await?;
        let Err(ToolFailure::Registered(error, _)) = server.read_flows(params).await else {
            return Err("preparation must fail after the readiness timeout".into());
        };
        assert_eq!(
            error.registered().slug(),
            errors::server::read_unavailable::SLUG
        );
        assert_eq!(error.wire_code(), "temporarily_unavailable");
        Ok(())
    }

    #[tokio::test]
    async fn exact_source_of_a_git_revision_uses_committed_bytes() -> TestResult {
        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        crate::server::hermetic_workspace(directory.path(), "")?;
        let path = directory.path().join("index.ts");
        std::fs::write(&path, "export function known() { return 1; }\n")?;
        rift_history::fixture::commit_all(directory.path(), "introduce known");
        std::fs::write(&path, "export function known() { return 2; }\n")?;
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let params = serde_json::from_value(json!({
            "fqdn": request()?.fqdn, "revision": "HEAD"
        }))?;
        let SymbolCandidatesResult { candidates, .. } = read_one(&server, params).await?;
        let source = &candidates[0].sources[0].uri;
        let commit = source.selector("revision").ok_or("commit pin")?;
        assert_eq!(commit.len(), 40);
        assert_eq!(
            source.range().ok_or("committed range")?.start,
            "export ".len() as u64
        );
        let resource = server.read_source_resource(&source.to_string()).await?;
        let [rmcp::model::ResourceContents::TextResourceContents { text, .. }] =
            resource.contents.as_slice()
        else {
            return Err("committed source bytes".into());
        };
        assert_eq!(text, "function known() { return 1; }");
        Ok(())
    }

    #[tokio::test]
    async fn staged_edges_reuse_the_snapshot_within_one_answer() -> TestResult {
        let directory = tempfile::tempdir()?;
        crate::server::hermetic_workspace(directory.path(), "[global]\nenabled = false\n")?;
        rift_history::fixture::init(directory.path());
        std::fs::write(
            directory.path().join("index.ts"),
            "export function known() {}\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "source");
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let before = crate::server::SOURCE_STATE_BUILDS.get();
        crate::server::one_source_state(async {
            for _ in 0..2 {
                let selection = rift_server::SourceStateSelection {
                    revision: None,
                    cached: true,
                    submodule: None,
                };
                let params = serde_json::from_value(
                    json!({"fqdn": "rift://symbol/typescript/index#known"}),
                )?;
                server
                    .edges_in_state(selection, params, EdgeCut::Every)
                    .await?;
            }
            TestResult::Ok(())
        })
        .await?;
        assert_eq!(crate::server::SOURCE_STATE_BUILDS.get() - before, 1);
        Ok(())
    }

    /// The symbols, their edges and the places of these edges are read from one snapshot of
    /// the commit, for `symbols` and for `edges`.
    #[tokio::test]
    async fn an_answer_at_a_commit_builds_one_snapshot() -> TestResult {
        use crate::parameters::Parameters;
        use crate::server::{SOURCE_STATE_BUILDS, one_source_state};

        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        crate::server::hermetic_workspace(directory.path(), "[global]\nenabled = false\n")?;
        std::fs::write(
            directory.path().join("index.ts"),
            "export function leaf() { return 1; }\nexport function known() { return leaf(); }\nexport function caller() { return known(); }\n",
        )?;
        rift_history::fixture::commit_all(directory.path(), "call in a row");
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let id = |name: &str| format!("rift://symbol/typescript/index#{name}");
        let request = json!({"symbol": [id("known"), id("leaf")], "context": "revision=HEAD"});

        let before = SOURCE_STATE_BUILDS.get();
        let symbols = server.symbols(
            Parameters(serde_json::from_value(request.clone())?),
            rmcp::model::Extensions::new(),
        );
        let Json(answer) = Box::pin(one_source_state(symbols)).await?;
        let answer = serde_json::to_string(&answer)?;
        assert!(answer.contains(&id("caller")), "{answer}");
        assert_eq!(SOURCE_STATE_BUILDS.get() - before, 1, "symbols");

        let before = SOURCE_STATE_BUILDS.get();
        let edges = server.edges(Parameters(serde_json::from_value(request)?));
        let Json(answer) = Box::pin(one_source_state(edges)).await?;
        let answer = serde_json::to_string(&answer)?;
        assert!(answer.contains(&id("caller")), "{answer}");
        assert_eq!(
            SOURCE_STATE_BUILDS.get() - before,
            1,
            "edges read the commit from memory"
        );
        Ok(())
    }

    /// Answers share the index of a commit held in memory. `HEAD` names another one after
    /// the next commit; a search prepares the documentation its answer needs.
    #[tokio::test]
    async fn answers_in_progress_share_the_snapshot_of_a_commit() -> TestResult {
        use crate::server::{SOURCE_STATE_BUILDS, one_source_state};

        let directory = tempfile::tempdir()?;
        rift_history::fixture::init(directory.path());
        crate::server::hermetic_workspace(directory.path(), "[global]\nenabled = false\n")?;
        let source = directory.path().join("index.ts");
        std::fs::write(&source, "export function leaf() { return 1; }\n")?;
        std::fs::write(directory.path().join("README.md"), "# Guide\n")?;
        rift_history::fixture::commit_all(directory.path(), "one");
        let server =
            RiftMcp::build_settled(directory.path(), WorkspaceIndexLimits::default()).await?;
        let deadline = server.request_deadline().await;
        let resolved = server
            .published_workspace(
                crate::server::wire::ErrorPhase::Read,
                deadline,
                crate::server::StoreRead::Unread,
            )
            .await
            .map_err(|error| format!("{error:?}"))?;
        let documented = |revision: &str, documentation: rift_index::SnapshotDocumentation| {
            let selection = rift_server::SourceStateSelection {
                revision: Some(rift_protocol::read::RevisionId(revision.to_owned())),
                cached: false,
                submodule: None,
            };
            let (server, resolved) = (&server, &resolved);
            Box::pin(one_source_state(async move {
                // The answer goes on while the next one reads.
                let reads = server
                    .source_state_snapshot(resolved, selection, documentation)
                    .await;
                (reads, crate::server::SOURCE_STATE.with(Arc::clone))
            }))
        };
        let at = |revision: &str| documented(revision, super::SNAPSHOT_DOCUMENTATION);

        let before = SOURCE_STATE_BUILDS.get();
        let commit = rift_history::Repository::open(directory.path())?
            .resolve("HEAD")?
            .commit_id();
        let ((first, first_answer), (second, second_answer)) =
            tokio::join!(at("HEAD"), at(&commit));
        let first = first.map_err(|error| format!("{error:?}"))?;
        let second = second.map_err(|error| format!("{error:?}"))?;
        assert!(
            Arc::ptr_eq(
                &first.workspace_index_handle(),
                &second.workspace_index_handle()
            ),
            "memory reads share the commit index"
        );
        assert!(Arc::ptr_eq(&first, &second), "one commit, one snapshot");
        assert_eq!(SOURCE_STATE_BUILDS.get() - before, 1);

        std::fs::write(&source, "export function leaf() { return 2; }\n")?;
        rift_history::fixture::commit_all(directory.path(), "two");
        let (next, _) = at("HEAD").await;
        let next = next.map_err(|error| format!("{error:?}"))?;
        assert!(!Arc::ptr_eq(&first, &next), "HEAD names another commit");

        drop((first_answer, second_answer));
        let (again, _) = at(&commit).await;
        let again = again.map_err(|error| format!("{error:?}"))?;
        assert!(!Arc::ptr_eq(&first, &again), "no answer held it any more");

        let sources = |reads: &Arc<crate::server::ReadService>| {
            reads.documentation_snapshot().index().sources.clone()
        };
        // Searches share a prepared snapshot with documentation; symbol reads can use memory.
        let collected = rift_index::SnapshotDocumentation::Collected;
        let (searched, _searched_answer) = documented("HEAD", collected).await;
        let searched = searched.map_err(|error| format!("{error:?}"))?;
        assert!(!sources(&searched).is_empty());
        let (repeated, _repeated_answer) = documented("HEAD", collected).await;
        let repeated = repeated.map_err(|error| format!("{error:?}"))?;
        assert!(
            Arc::ptr_eq(&searched, &repeated),
            "searches share the prepared documentation"
        );
        let (read, _read_answer) = at("HEAD").await;
        let read = read.map_err(|error| format!("{error:?}"))?;
        assert_eq!(read.workspace_index_handle().symbols("leaf")?.len(), 1);

        let (read, _older_answer) = at(&commit).await;
        let read = read.map_err(|error| format!("{error:?}"))?;
        assert!(sources(&read).is_empty());
        let (searched, _older_searched) = documented(&commit, collected).await;
        let searched = searched.map_err(|error| format!("{error:?}"))?;
        assert!(!sources(&searched).is_empty(), "a search needs it");
        Ok(())
    }

    #[tokio::test]
    async fn an_exact_read_during_preparation_fails_after_the_readiness_timeout() -> TestResult {
        let (_directory, assembled) = crate::server::tests::starting_fixture().await?;
        let Err(ToolFailure::Registered(failure, _)) =
            read_one(&assembled.server, request()?).await
        else {
            return Err("a read during preparation fails once the readiness timeout ends".into());
        };
        assert_eq!(failure.slug(), errors::server::read_unavailable::SLUG);
        Ok(())
    }

    #[tokio::test]
    async fn exact_symbol_waiting_for_capture_capacity_observes_cancellation() -> TestResult {
        let (_directory, mut server) = fixture().await?;
        server.lanes = WorkerLanes::isolated(1);
        let pool = server.lanes.read.clone();
        let (started, admitted) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::sync_channel(0);
        let task = tokio::spawn(async move {
            pool.run("hold exact symbol capture permit", move || {
                let _ = started.send(());
                let _ = held.recv();
                Ok(())
            })
            .await
        });
        admitted.await?;

        let asked = request()?;
        let mut pending =
            Box::pin(async { server.read_symbols(asked).await.map(|answer| answer.0) });
        crate::server::tests::waits_after(
            pending.as_mut(),
            || server.lanes.gate.read_waits() > 0,
            "the read waits for the held permit",
        )
        .await;
        server.validation.cancellation.cancel();
        // The permit is held until the release below, so only the cancellation can end the read.
        let result = tokio::time::timeout(Duration::from_secs(30), pending).await;
        let _ = release.send(());
        task.await??;
        let Err(ToolFailure::Registered(failure, _)) = result? else {
            return Err("a cancelled capture must refuse the exact read".into());
        };
        assert_eq!(
            failure.registered().slug(),
            errors::server::read_cancelled::SLUG
        );
        Ok(())
    }

    #[tokio::test]
    async fn an_edge_selection_key_waits_for_a_read_worker() -> TestResult {
        let (_directory, mut server) = edge_server("export function hub() {}\n").await?;
        server.lanes = WorkerLanes::isolated(1);
        let held = Arc::clone(&server.lanes.read.operations)
            .acquire_owned()
            .await?;
        for cached in [true, false] {
            let selection = rift_server::SourceStateSelection {
                revision: None,
                cached,
                submodule: (!cached).then(|| "child".to_owned()),
            };
            let mut reading = Box::pin(server.edge_selection_key(selection));
            assert!(futures_util::poll!(reading.as_mut()).is_pending());
        }
        drop(held);
        let selection = rift_server::SourceStateSelection {
            revision: None,
            cached: true,
            submodule: None,
        };
        let (_, key) = server.edge_selection_key(selection).await?;
        assert!(matches!(
            key,
            crate::server::commit_reads::SourceStateKey::Index(_)
        ));
        Ok(())
    }
}
