//! Shared naming for package and runtime targets of every engine edge kind.

use std::sync::Arc;

use rift_error::RiftError;
use rift_protocol::identity::{Registry, ReleaseOrigin, SymbolFqdn};
use rift_protocol::read::{EdgeKind, ReadWarning, SourceUnitSpan, SymbolKind};
use rift_protocol::revision::Revision;
use rift_search::sparql::RevisionIri;
use rift_server::{CalleePackage, PackageCallee};

use super::{AdjacencyWalk, candidate_request, candidate_symbol, claim_request, coverage_failure};

#[derive(Clone)]
pub(super) struct NamedTarget {
    pub(super) id: SymbolFqdn,
    pub(super) contribution: Option<SourceUnitSpan>,
    pub(super) revision: Revision,
}

impl AdjacencyWalk<'_> {
    pub(super) async fn name_package_calls(
        &mut self,
        calls: &mut rift_server::GraphCalls,
        lookup_details: bool,
    ) -> Result<(), RiftError> {
        let packages = std::mem::take(&mut calls.packages);
        let callees = packages
            .iter()
            .map(|(callee, _)| callee.clone())
            .collect::<Vec<_>>();
        let named = self
            .name_package_targets(&callees, EdgeKind::Calls, lookup_details)
            .await?;
        for ((callee, occurrences), target) in packages.into_iter().zip(named) {
            if let Some(target) = target {
                calls.name_package_call(
                    &callee,
                    target.id,
                    occurrences,
                    (target.contribution, Some(target.revision)),
                );
            } else {
                calls.complete = false;
            }
        }
        Ok(())
    }

    pub(super) async fn name_package_targets(
        &mut self,
        callees: &[PackageCallee],
        kind: EdgeKind,
        lookup_details: bool,
    ) -> Result<Vec<Option<NamedTarget>>, RiftError> {
        let named = self
            .name_package_targets_unreported(callees, kind, lookup_details)
            .await?;
        let dropped = named.iter().filter(|identity| identity.is_none()).count();
        self.report_missing_targets(kind, dropped);
        Ok(named)
    }

    /// Names package targets like [`Self::name_package_targets`]; the caller reports the
    /// targets that stay unnamed with [`Self::report_missing_targets`].
    pub(super) async fn name_package_targets_unreported(
        &mut self,
        callees: &[PackageCallee],
        kind: EdgeKind,
        lookup_details: bool,
    ) -> Result<Vec<Option<NamedTarget>>, RiftError> {
        if callees.is_empty() {
            return Ok(Vec::new());
        }
        let installed = if let Some(installed) = self.use_installed {
            installed
        } else {
            let installed = if self.configuration.enabled {
                if self.remaining.requests_max == 0 {
                    return Ok(vec![None; callees.len()]);
                }
                claim_request(&mut self.remaining, &mut self.reached)?;
                let client = self.server.global.client(&self.configuration).await?;
                let capabilities = client.capabilities().await?;
                !capabilities
                    .supported_features
                    .iter()
                    .any(|feature| feature == "declarations")
            } else {
                true
            };
            self.use_installed = Some(installed);
            installed
        };
        if installed {
            self.capture_installed_targets(callees, kind).await
        } else {
            self.name_published_targets(callees, kind, lookup_details)
                .await
        }
    }

    async fn name_published_targets(
        &mut self,
        callees: &[PackageCallee],
        kind: EdgeKind,
        lookup_details: bool,
    ) -> Result<Vec<Option<NamedTarget>>, RiftError> {
        let client = self.server.global.client(&self.configuration).await?;
        let client = client.with_read_context(crate::global::importer_context(
            self.resolved.published.reads.dependency_context(),
        )?)?;
        let declarations = crate::global::callee_declarations_bounded(
            &client,
            callees,
            &mut self.remaining.requests_max,
        )
        .await?;
        self.acquired
            .publication
            .join(&declarations.publication)
            .map_err(crate::global::publication_failure)?;
        let dependencies = self.resolved.published.reads.dependency_context();
        let mut named = Vec::with_capacity(callees.len());
        for callee in callees {
            let Some(declaration) = declarations.declaration(callee) else {
                named.push(None);
                continue;
            };
            if !release_matches(callee, &declaration.id, &declaration.revision, dependencies)? {
                named.push(None);
                continue;
            }
            let registry = declaration
                .target_origin
                .as_ref()
                .and_then(ReleaseOrigin::registry);
            if let CalleePackage::Installed(package) = callee.package()
                && declaration.id.matches_namespace(&package.namespace()?)
                && registry.map(Registry::as_str) != Some(package.registry.as_str())
            {
                named.push(None);
                continue;
            }
            let selected_revision = RevisionIri::parse(&declaration.revision.to_string())?;
            let existing = self.acquired.named_package_symbols.get(&declaration.id);
            let held = existing.filter(|(_, revision)| revision == &selected_revision);
            if held.is_some_and(|(symbol, _)| symbol.registry.as_ref() != registry) {
                named.push(None);
                continue;
            }
            if (lookup_details || type_target(kind)) && held.is_none() {
                if self.remaining.requests_max == 0 {
                    named.push(None);
                    continue;
                }
                claim_request(&mut self.remaining, &mut self.reached)?;
                let answer = client
                    .symbols_with_evidence(&candidate_request(
                        &declaration.id,
                        &declaration.revision,
                        registry,
                    )?)
                    .await?;
                self.acquired
                    .publication
                    .observe(&answer.evidence)
                    .map_err(crate::global::publication_failure)?;
                let revision = answer.value.revision;
                let Some(rift_protocol::symbol_read::SymbolCandidatesResult::Candidates {
                    mut candidates,
                    pagination,
                    ..
                }) = answer.value.symbols.into_iter().next()
                else {
                    named.push(None);
                    continue;
                };
                if candidates.len() != 1 || pagination.total != 1 {
                    named.push(None);
                    continue;
                }
                let symbol = candidate_symbol(&candidates.remove(0), registry.cloned())?;
                if revision != declaration.revision
                    || type_target(kind) && !symbol.kinds.contains(&SymbolKind::Type)
                {
                    named.push(None);
                    continue;
                }
                // The logical projection uses one selected symbol. Each use retains
                // the particular release its independently verified position named.
                self.acquired
                    .named_package_symbols
                    .entry(declaration.id.clone())
                    .or_insert((symbol, selected_revision));
            } else if type_target(kind)
                && held.is_none_or(|(symbol, _)| !symbol.kinds.contains(&SymbolKind::Type))
            {
                named.push(None);
                continue;
            }
            named.push(Some(NamedTarget {
                id: declaration.id,
                contribution: declaration.target_source,
                revision: declaration.revision,
            }));
        }
        Ok(named)
    }

    async fn capture_installed_targets(
        &mut self,
        callees: &[PackageCallee],
        kind: EdgeKind,
    ) -> Result<Vec<Option<NamedTarget>>, RiftError> {
        let (_, roots) = self.local.as_ref().ok_or_else(coverage_failure)?;
        let roots = roots.clone();
        let tree = self.server.root.clone();
        let configuration = self
            .resolved
            .published
            .configuration
            .accepted_for_tool(super::super::super::super::wire::ErrorPhase::Read)
            .map_err(|_| coverage_failure())?;
        let callees = callees.to_vec();
        let maximum = usize::try_from(self.remaining.bytes_max).unwrap_or(usize::MAX);
        let end = self.deadline.at();
        let mut analyses = std::mem::take(&mut self.installed_analyses);
        let (targets, analyses) = self
            .server
            .blocking
            .run("capture installed engine targets", move || {
                let mut retained = 0usize;
                let mut targets = Vec::with_capacity(callees.len());
                for callee in callees {
                    if tokio::time::Instant::now() >= end || retained == maximum {
                        targets.push(None);
                        continue;
                    }
                    let target = analyses.target(callee, &roots, &tree, &configuration).ok();
                    let target = target.filter(|target| {
                        !type_target(kind) || target.symbol.kinds.contains(&SymbolKind::Type)
                    });
                    if let Some(target) = target {
                        if let Some(bytes) = retained
                            .checked_add(target.retained_bytes())
                            .filter(|bytes| *bytes <= maximum)
                        {
                            retained = bytes;
                            targets.push(Some(target));
                        } else {
                            targets.push(None);
                        }
                    } else {
                        targets.push(None);
                    }
                }
                Ok((targets, analyses))
            })
            .await?;
        self.installed_analyses = analyses;
        let mut named = Vec::with_capacity(targets.len());
        for target in targets {
            let Some(target) = target else {
                named.push(None);
                continue;
            };
            let identity = target.id()?.clone();
            if !release_matches(
                &target.callee,
                &identity,
                &target.revision,
                self.resolved.published.reads.dependency_context(),
            )? {
                named.push(None);
                continue;
            }
            let incumbent = self.acquired.installed.get(&identity);
            if incumbent
                .is_some_and(|held| held.revision == target.revision && !held.same_origin(&target))
            {
                named.push(None);
                continue;
            }
            self.remaining.bytes_max = self
                .remaining
                .bytes_max
                .checked_sub(
                    u64::try_from(target.retained_bytes()).map_err(|_| coverage_failure())?,
                )
                .ok_or_else(coverage_failure)?;
            named.push(Some(NamedTarget {
                id: identity.clone(),
                contribution: Some(target.target_source.clone()),
                revision: target.revision.clone(),
            }));
            match incumbent {
                None => {
                    self.acquired.installed.insert(identity, Arc::new(target));
                }
                Some(held) if !held.same_capture(&target) => {
                    self.acquired.installed_witnesses.push(Arc::new(target));
                }
                Some(_) => {}
            }
        }
        Ok(named)
    }

    pub(super) fn report_missing_targets(&mut self, kind: EdgeKind, dropped: usize) {
        if dropped == 0 {
            return;
        }
        self.acquired.partial = true;
        if kind == EdgeKind::Calls {
            self.acquired.warnings.push(ReadWarning::CalleesDropped {
                callees: u64::try_from(dropped).unwrap_or(u64::MAX),
                detail: "the engine named package or runtime positions whose admitted sources or exact publications established no declaration, so this answer omits those calls".to_owned(),
            });
        }
        self.acquired.warnings.push(ReadWarning::EdgeCoverageMissing {
            kinds: vec![kind],
            detail: format!("{dropped} engine targets for {} could not be named within the accepted source, publication and read bounds, so this answer keeps the independently established edges", kind.as_ref()),
        });
    }
}

fn type_target(kind: EdgeKind) -> bool {
    matches!(
        kind,
        EdgeKind::HasType | EdgeKind::Extends | EdgeKind::Implements
    )
}

fn release_matches(
    callee: &PackageCallee,
    identity: &SymbolFqdn,
    revision: &Revision,
    context: &rift_dependency::DependencyContext,
) -> Result<bool, RiftError> {
    let identity = SymbolFqdn::parse(identity.as_str())?;
    let observed = match callee.package() {
        CalleePackage::Installed(package) if identity.matches_namespace(&package.namespace()?) => {
            Some(package.release()?)
        }
        CalleePackage::Runtime(runtime) if identity.matches_namespace(&runtime.namespace()?) => {
            Some(runtime.release()?)
        }
        _ => context
            .select_release(&identity.namespace(), None)
            .ok()
            .flatten(),
    };
    Ok(observed.as_ref() == Some(revision))
}
