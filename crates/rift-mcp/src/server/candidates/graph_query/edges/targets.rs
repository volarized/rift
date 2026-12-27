//! Shared naming for package and runtime targets of every engine edge kind.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_error::RiftError;
use rift_protocol::identity::{Registry, ReleaseOrigin, SymbolAddress, SymbolAddressNamespace};
use rift_protocol::mcp_edges::EdgeWarning;
use rift_protocol::mcp_symbol::SymbolCandidateReads;
use rift_protocol::occurrence::StoredOccurrence;
use rift_protocol::read::{EdgeDerivation, EdgeKind, ReadWarning, SourceUnitSpan, SymbolKind};
use rift_protocol::revision::Revision;
use rift_protocol::symbol_read::{SYMBOL_FQDNS_MAX, SymbolFqdns};
use rift_search::sparql::RevisionIri;
use rift_server::{CalleePackage, PackageCallee};

use super::super::super::super::{ResolvedWorkspace, RiftMcp};
use super::super::exact::candidate_owner;
use super::{
    AdjacencyWalk, candidate_pages, candidate_request, candidate_symbol, coverage_failure,
};
use crate::global::answers::{Known, Miss, StandardAnswers, StandardTarget};

#[derive(Clone)]
pub(super) struct NamedTarget {
    pub(super) id: SymbolAddress,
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
            let installed = !self.index_names_declarations().await;
            self.use_installed = Some(installed);
            installed
        };
        if !installed {
            let client = self.server.global.client(&self.configuration).await?;
            let end = self.index_end();
            let request = Box::pin(self.name_published_targets(callees, kind, lookup_details));
            match client.answer_by(end, "symbols", request).await {
                Ok(named) => return Ok(named),
                Err(error) if is_index_failure(&error) => self.continue_without_index(&error),
                Err(error) => return Err(error),
            }
        }
        self.capture_installed_targets(callees, kind).await
    }

    /// When the walk stops waiting for the global index, so installed sources still name the
    /// targets before the read deadline.
    fn index_end(&self) -> tokio::time::Instant {
        self.deadline.graph_walk_end(self.resolved.capture_elapsed)
    }

    /// Whether the global index names declarations for this walk: access is on, the index
    /// answers, and it advertises the feature.
    async fn index_names_declarations(&mut self) -> bool {
        self.index_capabilities().await.is_some_and(|capabilities| {
            capabilities
                .supported_features
                .iter()
                .any(|feature| feature == "declarations")
        })
    }

    /// What the global index advertises; none with access off, or once a request of this walk
    /// failed.
    pub(super) async fn index_capabilities(&mut self) -> Option<rift_cloud_client::Capabilities> {
        if !self.configuration.enabled || self.index_failed {
            return None;
        }
        let answer = match self.server.global.client(&self.configuration).await {
            Ok(client) => {
                client
                    .answer_by(self.index_end(), "getStats", client.capabilities())
                    .await
            }
            Err(error) => Err(error),
        };
        match answer {
            Ok(capabilities) => Some(capabilities),
            Err(error) => {
                self.continue_without_index(&error);
                None
            }
        }
    }

    /// Names the package targets of the rest of this walk from their installed sources, as
    /// with global access off, after a request to the global index failed with `error`.
    fn continue_without_index(&mut self, error: &RiftError) {
        self.server
            .global
            .observe(crate::global::failure_state(error));
        rift_tracing::warn!(
            component = "edges",
            %error,
            "the global index names no package target of this walk; installed sources do"
        );
        self.index_failed = true;
        self.use_installed = Some(true);
    }

    async fn name_published_targets(
        &mut self,
        callees: &[PackageCallee],
        kind: EdgeKind,
        lookup_details: bool,
    ) -> Result<Vec<Option<NamedTarget>>, RiftError> {
        let client = self.server.global.client(&self.configuration).await?;
        let client = crate::global::served_client(
            &client,
            self.resolved.published.reads.dependency_context(),
            &self.configuration.registries,
        )?;
        let declarations =
            crate::global::callee_declarations(&client, &self.configuration.registries, callees)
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
                && declaration.revision.answers_for(&package.namespace()?)
                && registry.map(Registry::as_str) != Some(package.registry.as_str())
            {
                named.push(None);
                continue;
            }
            let selected_revision = RevisionIri::of(&declaration.revision)?;
            let existing = self.acquired.named_package_symbols.get(&declaration.id);
            let held = existing.filter(|(_, revision)| revision == &selected_revision);
            if held.is_some_and(|(symbol, _)| symbol.registry.as_ref() != registry) {
                named.push(None);
                continue;
            }
            if (lookup_details || type_target(kind)) && held.is_none() {
                let answer = candidate_pages(
                    &client,
                    &candidate_request(&declaration.id, &declaration.revision, registry),
                    &mut self.acquired.publication,
                )
                .await?;
                let revision = answer.revision;
                let Some(rift_protocol::symbol_read::SymbolCandidatesResult {
                    mut candidates, ..
                }) = answer.symbols.into_iter().next()
                else {
                    named.push(None);
                    continue;
                };
                if candidates.len() != 1 {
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
        let end = self.deadline.at();
        let refusals = Arc::clone(&self.resolved.published.engine_inventory.refusals);
        let mut analyses = std::mem::take(&mut self.installed_analyses);
        let (targets, analyses) = self
            .server
            .lanes
            .read
            .run("capture installed engine targets", move || {
                let mut targets = Vec::with_capacity(callees.len());
                for callee in callees {
                    if tokio::time::Instant::now() >= end {
                        return Err(rift_error::errors::server::read_unavailable()
                            .operation("edge target capture")
                            .detail(
                                "the readiness deadline expired while capturing installed targets",
                            )
                            .error());
                    }
                    let target = analyses
                        .target(callee, &roots, &tree, &configuration, &refusals)
                        .ok();
                    let target = target.filter(|target| {
                        !type_target(kind) || target.symbol.kinds.contains(&SymbolKind::Type)
                    });
                    targets.push(target);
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

/// Whether a request to the global index ended in `error`, rather than a check of what it
/// answered.
fn is_index_failure(error: &RiftError) -> bool {
    let slug = error.slug();
    slug.as_str().starts_with("rift.client.")
        || slug == rift_error::errors::server::read_unavailable::SLUG
}

fn type_target(kind: EdgeKind) -> bool {
    matches!(
        kind,
        EdgeKind::HasType | EdgeKind::Extends | EdgeKind::Implements
    )
}

fn release_matches(
    callee: &PackageCallee,
    identity: &SymbolAddress,
    revision: &Revision,
    context: &rift_dependency::DependencyContext,
) -> Result<bool, RiftError> {
    SymbolAddress::parse(identity.as_str())?;
    let Some(owner) = revision.owner() else {
        return Ok(false);
    };
    let observed = match callee.package() {
        CalleePackage::Installed(package) if revision.answers_for(&package.namespace()?) => {
            Some(package.release()?)
        }
        CalleePackage::Runtime(runtime) if revision.answers_for(&runtime.namespace()?) => {
            Some(runtime.release()?)
        }
        _ => context.select_release(&owner, None).ok().flatten(),
    };
    Ok(observed.as_ref() == Some(revision))
}

/// Owners outside the project of the addresses that analysis named by syntax.
pub(in crate::server::candidates) type TargetOwners =
    BTreeMap<SymbolAddress, SymbolAddressNamespace>;

/// Accepted declarations of name-only targets, by asked address and release.
#[derive(Clone, Debug, Default)]
pub(in crate::server::candidates) struct StandardTargets {
    /// The release each asked address resolves at.
    releases: BTreeMap<SymbolAddress, Revision>,
    accepted: BTreeMap<(SymbolAddress, Revision), StandardTarget>,
    /// The asked addresses the index answered it holds no candidate for.
    absent: BTreeSet<SymbolAddress>,
    /// The read deadline passed before every request was answered.
    deadline_passed: bool,
    /// The state of the global index at the first request that failed.
    failure: Option<crate::global::RouteState>,
    /// What kept standard library targets without a source, for the answer to say.
    library: Vec<EdgeWarning>,
}

impl StandardTargets {
    /// `record` with the accepted declaration as its target, resolved at the release the
    /// index answered; any other record unchanged.
    pub(super) fn apply<'record>(
        &self,
        record: &'record StoredOccurrence,
    ) -> Cow<'record, StoredOccurrence> {
        let Some(target) = self.accepted(record) else {
            return Cow::Borrowed(record);
        };
        let mut named = record.clone();
        Self::name(&mut named, target);
        Cow::Owned(named)
    }

    /// `record` with the accepted declaration as its target, in place.
    pub(in crate::server::candidates) fn apply_owned(
        &self,
        mut record: StoredOccurrence,
    ) -> StoredOccurrence {
        if let Some(target) = self.accepted(&record) {
            Self::name(&mut record, target);
        }
        record
    }

    /// Whether no declaration was accepted, so that every record keeps its target.
    pub(in crate::server::candidates) fn names_none(&self) -> bool {
        self.accepted.is_empty()
    }

    /// Where the accepted declaration that defines `symbol` is, when one was accepted.
    pub(in crate::server::candidates) fn place_of(
        &self,
        symbol: &SymbolAddress,
    ) -> Option<ReleasePlace> {
        let target = self.accepted.values().find(|target| &target.id == symbol)?;
        let rift_protocol::identity::SourceTarget::Path(path) = target.source.target() else {
            return None;
        };
        Some(ReleasePlace {
            path: path.clone(),
            line: target.line,
            release: target.revision.release_name()?,
        })
    }

    /// Whether the index answered that it holds no candidate for `symbol`.
    pub(in crate::server::candidates) fn is_absent(&self, symbol: &SymbolAddress) -> bool {
        self.absent.contains(symbol)
    }

    /// The address of the accepted declaration that defines `asked`, such as the one in
    /// `alloc` for a `std` address.
    pub(in crate::server::candidates) fn definition_of(
        &self,
        asked: &SymbolAddress,
    ) -> Option<&SymbolAddress> {
        let release = self.releases.get(asked)?;
        self.accepted
            .get(&(asked.clone(), release.clone()))
            .map(|target| &target.id)
    }

    fn accepted(&self, record: &StoredOccurrence) -> Option<&StandardTarget> {
        if !is_name_only(record) {
            return None;
        }
        let asked = &record.target.candidate.owner;
        let release = self.releases.get(asked)?;
        if record
            .target
            .revision
            .as_ref()
            .is_some_and(|revision| revision != release)
        {
            return None;
        }
        self.accepted.get(&(asked.clone(), release.clone()))
    }

    fn name(record: &mut StoredOccurrence, target: &StandardTarget) {
        record.target.candidate.owner = target.id.clone();
        record.target.symbol = target.id.clone();
        record.target.source = Some(target.source.clone());
        record.target.revision = Some(target.revision.clone());
        record.derivation = EdgeDerivation::Resolution;
    }

    /// The warning of an answer whose rows stay without a source because the read deadline
    /// passed before the global index answered.
    pub(in crate::server::candidates) fn warning(&self) -> Option<ReadWarning> {
        self.deadline_passed
            .then(|| ReadWarning::EdgeCoverageMissing {
                kinds: vec![EdgeKind::Calls, EdgeKind::HasType, EdgeKind::References],
                detail: "the read deadline passed before the global index named every standard library target, so those rows stay without a source".to_owned(),
            })
    }

    /// The warnings an answer carries for the standard library targets that stay without a
    /// source because the global index is off or did not answer.
    pub(in crate::server::candidates) fn library_warnings(&self) -> Vec<EdgeWarning> {
        self.library.clone()
    }

    /// The failure the first request ended in.
    fn fail(&mut self, state: crate::global::RouteState) {
        self.failure.get_or_insert(state);
    }

    /// Ends the read at its deadline with `asked` addresses unanswered.
    fn fail_at_deadline(&mut self, asked: usize) {
        self.deadline_passed = true;
        self.fail(crate::global::RouteState::Unavailable {
            kind: crate::global::FailureKind::Api,
            class: rift_protocol::read::GlobalFailureClass::Timeout,
        });
        rift_tracing::debug!(
            component = "edges",
            asked,
            accepted = 0_usize,
            "standard library request passed the read deadline"
        );
    }

    fn extend(
        &mut self,
        asked: &BTreeSet<SymbolAddress>,
        release: &Revision,
        accepted: Vec<StandardTarget>,
    ) {
        for address in asked {
            self.releases.insert(address.clone(), release.clone());
        }
        for target in accepted {
            if asked.contains(&target.asked) {
                self.accepted
                    .insert((target.asked.clone(), release.clone()), target);
            }
        }
    }
}

/// Whether the analyzer named `record`'s target by syntax alone: a use of a kind the global
/// index answers, with no declaration of the target.
fn is_name_only(record: &StoredOccurrence) -> bool {
    record.derivation == EdgeDerivation::Syntax
        && record.target.source.is_none()
        && record.kinds.iter().any(|kind| {
            matches!(
                kind,
                EdgeKind::Calls | EdgeKind::HasType | EdgeKind::References
            )
        })
}

/// A release to ask the global index at, with the registry it came from; a runtime has none.
pub(in crate::server::candidates) type AskedRelease =
    (Revision, Option<rift_protocol::identity::Registry>);

/// The release a name-only `record` asks at: the one the dependency context selects for the
/// owner of its target, and only when that is an exact version. A package is selected at
/// the registry the global index serves, so a package recorded from another registry is
/// never asked. A revision the record already names must be that release.
fn name_only_release(
    record: &StoredOccurrence,
    owners: &TargetOwners,
    context: &rift_dependency::DependencyContext,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> Option<AskedRelease> {
    if !is_name_only(record) {
        return None;
    }
    let owner = owners.get(&record.target.candidate.owner)?;
    let served = match owner {
        rift_protocol::identity::SymbolNamespace::Runtime { .. } => None,
        rift_protocol::identity::SymbolNamespace::Package { manager, .. } => {
            Some(registries.for_manager(manager)?)
        }
        _ => return None,
    };
    let (selected, registry) = context
        .select_release_origin(owner, served.as_ref(), None)
        .ok()??;
    selected.release_version()?;
    if registry != served {
        return None;
    }
    record
        .target
        .revision
        .as_ref()
        .is_none_or(|revision| revision == &selected)
        .then_some((selected, registry))
}

/// The addresses to ask for, grouped by release and registry.
fn name_only_groups<'record>(
    records: impl IntoIterator<Item = &'record StoredOccurrence>,
    owners: &TargetOwners,
    context: &rift_dependency::DependencyContext,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> BTreeMap<AskedRelease, BTreeSet<SymbolAddress>> {
    let mut groups = BTreeMap::<AskedRelease, BTreeSet<SymbolAddress>>::new();
    for record in records {
        if let Some(release) = name_only_release(record, owners, context, registries) {
            groups
                .entry(release)
                .or_default()
                .insert(record.target.candidate.owner.clone());
        }
    }
    groups
}

/// The addresses of the standard library that `records` use by name only.
fn library_targets<'record>(
    records: impl IntoIterator<Item = &'record StoredOccurrence>,
    owners: &TargetOwners,
) -> BTreeSet<SymbolAddress> {
    records
        .into_iter()
        .filter(|record| is_name_only(record))
        .map(|record| &record.target.candidate.owner)
        .filter(|address| is_library(owners, address))
        .cloned()
        .collect()
}

/// Whether the runtime of the standard library owns `address`.
fn is_library(owners: &TargetOwners, address: &SymbolAddress) -> bool {
    matches!(
        owners.get(address),
        Some(rift_protocol::identity::SymbolNamespace::Runtime { .. })
    )
}

/// The warning for `targets` standard library targets without a source, when the global index
/// is off or ended in `state`.
fn library_warning(state: crate::global::RouteState, targets: u64) -> Option<EdgeWarning> {
    use crate::global::{FailureKind, RouteState};
    if targets == 0 {
        return None;
    }
    match state {
        RouteState::Available => None,
        RouteState::Disabled => Some(EdgeWarning::GlobalAccessDisabled { targets }),
        RouteState::Unavailable { kind, class } => Some(match kind {
            FailureKind::Api => EdgeWarning::GlobalApiUnavailable {
                targets,
                failure_class: class,
            },
            FailureKind::Publication => EdgeWarning::GlobalPublicationIncompatible {
                targets,
                failure_class: class,
            },
            FailureKind::Response => EdgeWarning::GlobalResponseInvalid {
                targets,
                failure_class: class,
            },
        }),
    }
}

/// `addresses` by what the server holds for them. An address whose answer was refused is in
/// none of the parts.
#[derive(Debug, Default)]
struct KnownTargets {
    /// Nothing is held: the server must ask.
    asked: Vec<SymbolAddress>,
    accepted: Vec<StandardTarget>,
    /// The index answered that it holds no candidate.
    absent: BTreeSet<SymbolAddress>,
}

/// Splits `addresses` by what the server already holds for them.
fn split_known(
    answers: &mut StandardAnswers,
    generation: u64,
    (release, registry): &AskedRelease,
    addresses: BTreeSet<SymbolAddress>,
) -> KnownTargets {
    let now = tokio::time::Instant::now();
    let mut known = KnownTargets::default();
    for address in addresses {
        match answers.known(
            generation,
            &(address.clone(), release.clone(), registry.clone()),
            now,
        ) {
            Known::Accepted(target) => known.accepted.push(target),
            Known::Missing(Miss::Absent) => {
                known.absent.insert(address);
            }
            Known::Missing(Miss::Refused) => {}
            Known::Unknown => known.asked.push(address),
        }
    }
    known
}

/// The addresses of `asked` that `answer`, read at `release`, holds no candidate for.
pub(in crate::server::candidates) fn absent_targets(
    answer: &SymbolCandidateReads,
    asked: &BTreeSet<SymbolAddress>,
    (release, _): &AskedRelease,
) -> BTreeSet<SymbolAddress> {
    if &answer.revision != release {
        return BTreeSet::new();
    }
    answer
        .symbols
        .iter()
        .filter(|result| result.candidates.is_empty() && asked.contains(&result.fqdn))
        .map(|result| result.fqdn.clone())
        .collect()
}

/// The targets of `answer` at `release`, each with exactly one candidate that the release's
/// runtime or package defines, from the registry asked. The asked address stays with the
/// defining address the candidate names.
pub(in crate::server::candidates) fn accepted_targets(
    answer: SymbolCandidateReads,
    asked: &BTreeSet<SymbolAddress>,
    (release, registry): &AskedRelease,
) -> Vec<StandardTarget> {
    let Some(owner) = release.owner() else {
        return Vec::new();
    };
    if &answer.revision != release {
        return Vec::new();
    }
    let mut accepted = Vec::new();
    for result in answer.symbols {
        if !asked.contains(&result.fqdn) || result.candidates.len() != 1 {
            continue;
        }
        let candidate = &result.candidates[0];
        let defined_here =
            candidate_owner(candidate).is_ok_and(|defined| defined.address_namespace() == owner);
        let from_registry = candidate.sources.iter().all(|source| {
            source
                .origin
                .package
                .as_ref()
                .map(|package| package.registry.as_str())
                == registry
                    .as_ref()
                    .map(rift_protocol::identity::Registry::as_str)
        });
        let Some(source) = candidate
            .sources
            .first()
            .filter(|_| defined_here && from_registry)
        else {
            continue;
        };
        accepted.push(StandardTarget {
            asked: result.fqdn.clone(),
            id: candidate.symbol.fqdn.clone(),
            source: source.uri.clone(),
            line: source.line,
            revision: release.clone(),
            registry: registry.clone(),
        });
    }
    accepted
}

/// Where one declaration of a package or runtime release is: its file under the release, its
/// line when the index serves it, and the name of the release.
#[derive(Clone, Debug, PartialEq)]
pub(in crate::server) struct ReleasePlace {
    pub(in crate::server) path: String,
    pub(in crate::server) line: Option<u64>,
    pub(in crate::server) release: String,
}

impl RiftMcp {
    /// The places the server holds for `sources`, the declarations the global index named
    /// for earlier reads; a source it holds nothing for has no entry.
    pub(in crate::server) fn release_places(
        &self,
        sources: &BTreeSet<rift_protocol::identity::SourceAddress>,
    ) -> BTreeMap<rift_protocol::identity::SourceAddress, ReleasePlace> {
        if sources.is_empty() {
            return BTreeMap::new();
        }
        self.global.with_standard_answers(|answers| {
            answers
                .accepted_values()
                .filter(|target| sources.contains(&target.source))
                .filter_map(|target| {
                    let rift_protocol::identity::SourceTarget::Path(path) = target.source.target()
                    else {
                        return None;
                    };
                    Some((
                        target.source.clone(),
                        ReleasePlace {
                            path: path.clone(),
                            line: target.line,
                            release: target.revision.release_name()?,
                        },
                    ))
                })
                .collect()
        })
    }

    /// The standard library and package targets the global index names for the name-only
    /// uses a flows read walks. A flow to a symbol the project holds needs none, so that read
    /// sends no request.
    pub(in crate::server::candidates) async fn standard_targets_of_flows(
        &self,
        resolved: &ResolvedWorkspace,
        params: &rift_protocol::mcp_flows::FlowsToolParams,
        claims: &rift_index::ProviderClaims,
        deadline: tokio::time::Instant,
    ) -> StandardTargets {
        let reads = Arc::clone(&resolved.published.reads);
        let (params, claims) = (params.clone(), claims.clone());
        let found = self
            .lanes
            .read
            .run_while_awaited("flow name-only uses", move |_| {
                let uses = reads.flow_uses(&params, &claims).map_err(|reason| {
                    reason.read_error(
                        "flows",
                        &rift_protocol::symbol_read::SymbolReadErrorContext::new(
                            "flow name-only uses",
                        ),
                    )
                })?;
                let owners = reads.external_target_owners_of(&uses);
                Ok((uses, owners))
            })
            .await;
        let Ok((records, owners)) = found else {
            return StandardTargets::default();
        };
        let records = records.iter().collect::<Vec<_>>();
        self.standard_targets_of_uses(resolved, &records, &owners, deadline)
            .await
    }

    /// The standard library and package targets the global index names for the name-only
    /// uses among `records`.
    pub(in crate::server::candidates) async fn standard_targets_of_uses(
        &self,
        resolved: &ResolvedWorkspace,
        records: &[&StoredOccurrence],
        owners: &TargetOwners,
        deadline: tokio::time::Instant,
    ) -> StandardTargets {
        if !resolved
            .published
            .configuration
            .global_configuration()
            .enabled
        {
            let targets = u64::try_from(library_targets(records.iter().copied(), owners).len())
                .unwrap_or(u64::MAX);
            return StandardTargets {
                library: library_warning(crate::global::RouteState::Disabled, targets)
                    .into_iter()
                    .collect(),
                ..StandardTargets::default()
            };
        }
        let mut publication = rift_protocol::context::PublicationAgreement::Unread;
        let mut named = self
            .name_standard_targets(
                resolved,
                records.iter().copied(),
                owners,
                &mut publication,
                deadline,
            )
            .await;
        if let Some(state) = named.failure {
            let context = resolved.published.reads.dependency_context();
            let registries = &resolved
                .published
                .configuration
                .global_configuration()
                .registries;
            let unnamed = name_only_groups(records.iter().copied(), owners, context, registries)
                .into_values()
                .flatten()
                .filter(|address| is_library(owners, address))
                .filter(|address| !named.accepted.keys().any(|(asked, _)| asked == address))
                .collect::<BTreeSet<_>>();
            let targets = u64::try_from(unnamed.len()).unwrap_or(u64::MAX);
            named.library = library_warning(state, targets).into_iter().collect();
        }
        named
    }

    /// Keeps the accepted answers for the server's life, and that the index gave none for the
    /// other addresses of `asked`, `absent` or refused, until `failure_ttl` passes.
    pub(in crate::server::candidates) fn remember_standard_answers(
        &self,
        generation: u64,
        (release, registry): &AskedRelease,
        asked: &BTreeSet<SymbolAddress>,
        accepted: &[StandardTarget],
        absent: &BTreeSet<SymbolAddress>,
        failure_ttl: std::time::Duration,
    ) {
        self.global.with_standard_answers(|answers| {
            let now = tokio::time::Instant::now();
            for target in accepted {
                answers.accept(
                    generation,
                    (target.asked.clone(), release.clone(), registry.clone()),
                    target.clone(),
                );
            }
            for address in asked {
                if !accepted.iter().any(|target| &target.asked == address) {
                    let miss = if absent.contains(address) {
                        Miss::Absent
                    } else {
                        Miss::Refused
                    };
                    answers.miss(
                        generation,
                        (address.clone(), release.clone(), registry.clone()),
                        miss,
                        now,
                        failure_ttl,
                    );
                }
            }
        });
    }

    /// The global client, taken before any cached answer is read: a replaced endpoint or
    /// credential forgets its answers first. A refusal leaves `named` failed.
    async fn settled_client(
        &self,
        configuration: &rift_protocol::configuration::GlobalConfiguration,
        named: &mut StandardTargets,
    ) -> Option<(rift_cloud_client::GlobalClient, u64)> {
        match self.global.client_generation(configuration).await {
            Ok(slot) => Some(slot),
            Err(error) => {
                rift_tracing::debug!(component = "edges", %error, "standard library targets stay unnamed");
                named.fail(crate::global::failure_state(&error));
                None
            }
        }
    }

    /// Asks the global index for the declarations of targets that analysis named by syntax
    /// alone. Answers the server already holds are not asked again. A request that fails or
    /// does not finish by `deadline` leaves its targets unnamed.
    pub(super) async fn name_standard_targets<'record>(
        &self,
        resolved: &ResolvedWorkspace,
        records: impl IntoIterator<Item = &'record StoredOccurrence>,
        owners: &TargetOwners,
        publication: &mut rift_protocol::context::PublicationAgreement,
        deadline: tokio::time::Instant,
    ) -> StandardTargets {
        let configuration = resolved.published.configuration.global_configuration();
        let context = resolved.published.reads.dependency_context();
        let mut named = StandardTargets::default();
        if !configuration.enabled {
            return named;
        }
        let groups = name_only_groups(records, owners, context, &configuration.registries);
        if groups.is_empty() {
            return named;
        }
        let failure_ttl =
            std::time::Duration::from_millis(configuration.failure_ttl.milliseconds());
        let Some((slot, generation)) = self.settled_client(&configuration, &mut named).await else {
            return named;
        };
        let mut client = None;
        for (asked_release, addresses) in groups {
            let release = asked_release.0.clone();
            let known = self.global.with_standard_answers(|answers| {
                split_known(answers, generation, &asked_release, addresses)
            });
            named.absent.extend(known.absent);
            let held = known
                .accepted
                .iter()
                .map(|target| target.asked.clone())
                .collect::<BTreeSet<_>>();
            named.extend(&held, &release, known.accepted);
            for batch in known.asked.chunks(SYMBOL_FQDNS_MAX) {
                if client.is_none() {
                    match crate::global::served_client(&slot, context, &configuration.registries) {
                        Ok(built) => client = Some(built),
                        Err(error) => {
                            rift_tracing::debug!(component = "edges", %error, "standard library targets stay unnamed");
                            named.fail(crate::global::failure_state(&error));
                            return named;
                        }
                    }
                }
                let Some(client) = client.as_ref() else {
                    return named;
                };
                let Ok(fqdn) = SymbolFqdns::new(batch.to_vec()) else {
                    continue;
                };
                let request = rift_protocol::mcp_symbol::SymbolsRequest {
                    fqdn,
                    ..candidate_request(&batch[0], &release, None)
                };
                let answer = match client
                    .answer_by(deadline, "symbols", client.symbols_with_evidence(&request))
                    .await
                {
                    Ok(answer) => {
                        self.global.observe(crate::global::RouteState::Available);
                        answer
                    }
                    Err(error) => {
                        let state = crate::global::failure_state(&error);
                        self.global.observe(state);
                        if tokio::time::Instant::now() >= deadline {
                            named.fail_at_deadline(batch.len());
                            return named;
                        }
                        named.fail(state);
                        rift_tracing::debug!(component = "edges", %error, "standard library request failed");
                        continue;
                    }
                };
                if publication.observe(&answer.evidence).is_err() {
                    continue;
                }
                let asked = batch.iter().cloned().collect::<BTreeSet<_>>();
                let absent = absent_targets(&answer.value, &asked, &asked_release);
                let accepted = accepted_targets(answer.value, &asked, &asked_release);
                rift_tracing::debug!(
                    component = "edges",
                    asked = asked.len(),
                    accepted = accepted.len(),
                    "standard library targets"
                );
                self.remember_standard_answers(
                    generation,
                    &asked_release,
                    &asked,
                    &accepted,
                    &absent,
                    failure_ttl,
                );
                named.absent.extend(absent);
                named.extend(&asked, &release, accepted);
            }
        }
        named
    }
}

#[cfg(test)]
mod tests {
    use rift_dependency::{DependencyContext, StandardLibraryAnswer};
    use rift_protocol::dependencies::{PackageAvailability, PackageContextEntry, PackageSelector};
    use serde_json::json;

    use super::*;

    const RELEASE: &str = "pkg:stdlib/rust@1.98.1";
    const READ_TO_STRING: &str = "rift://symbol/rust/std/fs#read_to_string";

    fn context(selector: PackageSelector) -> DependencyContext {
        let mut context = DependencyContext::default();
        context.add_standard_libraries(StandardLibraryAnswer {
            entries: vec![PackageContextEntry::new(
                rift_dependency::STANDARD_LIBRARY_MANAGER,
                "rust",
                selector,
                PackageAvailability::Canonical,
            )],
            ..StandardLibraryAnswer::default()
        });
        context
    }

    fn runtime() -> SymbolAddressNamespace {
        SymbolAddressNamespace::Runtime {
            runtime: "rust".to_owned(),
        }
    }

    /// Every std address of the tests belongs to the rust runtime.
    fn owners(records: &[StoredOccurrence]) -> TargetOwners {
        records
            .iter()
            .filter(|record| record.target.candidate.owner.as_str().contains("/std/"))
            .map(|record| (record.target.candidate.owner.clone(), runtime()))
            .collect()
    }

    fn exact() -> DependencyContext {
        context(PackageSelector::Version("1.98.1".to_owned()))
    }

    /// A use in the project of `target`, matched by name only at `revision`.
    fn record(target: &str, revision: Option<&str>, derivation: &str) -> StoredOccurrence {
        let candidate = |owner: &str| json!({"owner": owner, "binding": {"module": "m"}, "provider": "syntax", "member": owner});
        let source = "rift://source?namespace=local&project=app&worktree=main&path=src/config.rs";
        let mut target = json!({"candidate": candidate(target), "symbol": target});
        if let Some(revision) = revision {
            target["revision"] = json!(revision);
        }
        serde_json::from_value(json!({
            "source": format!("{source}#10-20"),
            "key": "use:10",
            "owner": {
                "candidate": candidate("rift://symbol/rust/app/config#load"),
                "symbol": "rift://symbol/rust/app/config#load",
                "provider": "syntax",
                "member": "load",
                "source": format!("{source}#0-40"),
            },
            "target": target,
            "kind": "calls",
            "kinds": ["calls"],
            "provider": "static",
            "provider_revision": 1,
            "derivation": derivation,
        }))
        .expect("record")
    }

    fn std_record(target: &str) -> StoredOccurrence {
        record(target, Some(RELEASE), "syntax")
    }

    fn answer(revision: &str, entries: &[(&str, usize)]) -> SymbolCandidateReads {
        let symbols = entries
            .iter()
            .map(|(fqdn, count)| {
                let candidates = (0..*count)
                    .map(|ordinal| {
                        json!({
                            "symbol": {"fqdn": fqdn, "name": "read_to_string", "kind": "function"},
                            "binding": {"ordinal": ordinal.to_string()},
                            "sources": [{
                                "uri": "rift://source?namespace=stdlib&runtime=rust&revision=1.98.1&path=std/src/fs.rs#14024-14496",
                                "language": "rust",
                                "origin": {
                                    "location": "stdlib",
                                    "runtime": {"runtime": "rust", "version": "1.98.1"},
                                    "source_kind": "authored"
                                },
                            }],
                        })
                    })
                    .collect::<Vec<_>>();
                json!({
                    "fqdn": fqdn,
                    "candidates": candidates,
                    "pagination": {"page": 1, "pages": 1, "max_results": 10, "total": count},
                })
            })
            .collect::<Vec<_>>();
        serde_json::from_value(json!({"revision": revision, "symbols": symbols})).expect("answer")
    }

    fn registries() -> rift_protocol::configuration::RegistryConfiguration {
        rift_protocol::configuration::RegistryConfiguration::default()
    }

    fn address(text: &str) -> SymbolAddress {
        SymbolAddress::parse(text).expect("address")
    }

    #[test]
    fn name_only_uses_group_by_release_and_repeat_one_address_once() {
        let records = [
            std_record(READ_TO_STRING),
            std_record(READ_TO_STRING),
            std_record("rift://symbol/rust/std/path#Path"),
            // Resolved by the analyzer, already declared, or without a release: not asked.
            record(READ_TO_STRING, Some(RELEASE), "resolution"),
            record("rift://symbol/rust/app/config#Config", None, "syntax"),
        ];
        let groups = name_only_groups(&records, &owners(&records), &exact(), &registries());
        assert_eq!(groups.len(), 1);
        let asked = &groups[&(Revision::parse(RELEASE).expect("release"), None)];
        assert_eq!(
            asked.iter().map(SymbolAddress::as_str).collect::<Vec<_>>(),
            [
                "rift://symbol/rust/std/fs#read_to_string",
                "rift://symbol/rust/std/path#Path"
            ]
        );
    }

    #[test]
    fn a_release_that_names_no_exact_version_asks_nothing() {
        let records = [std_record(READ_TO_STRING)];
        for selector in [
            PackageSelector::Requirement("~1.98".to_owned()),
            PackageSelector::Requirement(">=0".to_owned()),
        ] {
            assert!(
                name_only_groups(
                    &records,
                    &owners(&records),
                    &context(selector),
                    &registries()
                )
                .is_empty()
            );
        }
        // A record that names another exact release than the context selects asks nothing.
        let other = [record(
            READ_TO_STRING,
            Some("pkg:stdlib/rust@1.98.0"),
            "syntax",
        )];
        assert!(name_only_groups(&other, &owners(&other), &exact(), &registries()).is_empty());
    }

    #[test]
    fn a_release_asks_at_most_one_hundred_addresses_per_request() {
        let records = (0..250)
            .map(|ordinal| std_record(&format!("rift://symbol/rust/std/fs#item{ordinal}")))
            .collect::<Vec<_>>();
        let groups = name_only_groups(&records, &owners(&records), &exact(), &registries());
        let asked = groups.values().next().expect("one group");
        let sizes = asked
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .chunks(SYMBOL_FQDNS_MAX)
            .map(<[SymbolAddress]>::len)
            .collect::<Vec<_>>();
        assert_eq!(sizes, [100, 100, 50]);
    }

    #[test]
    fn a_target_is_accepted_with_exactly_one_candidate_at_the_asked_release() {
        let release = Revision::parse(RELEASE).expect("release");
        let at = (release.clone(), None);
        let path = "rift://symbol/rust/std/path#Path";
        let asked = BTreeSet::from([address(READ_TO_STRING), address(path)]);
        let accepted = accepted_targets(
            answer(RELEASE, &[(READ_TO_STRING, 1), (path, 2)]),
            &asked,
            &at,
        );
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].id.as_str(), READ_TO_STRING);
        assert_eq!(accepted[0].revision, release);
        assert!(accepted[0].source.as_str().contains("path=std/src/fs.rs"));
        assert!(accepted_targets(answer(RELEASE, &[(READ_TO_STRING, 0)]), &asked, &at).is_empty());
        let other = answer("pkg:stdlib/rust@1.98.0", &[(READ_TO_STRING, 1)]);
        assert!(accepted_targets(other, &asked, &at).is_empty());
    }

    #[test]
    fn an_accepted_target_gives_its_row_the_declaration_and_release() {
        let release = Revision::parse(RELEASE).expect("release");
        let at = (release.clone(), None);
        let asked = BTreeSet::from([address(READ_TO_STRING)]);
        let mut named = StandardTargets::default();
        named.extend(
            &asked,
            &release,
            accepted_targets(answer(RELEASE, &[(READ_TO_STRING, 1)]), &asked, &at),
        );
        let row = std_record(READ_TO_STRING);
        let applied = named.apply(&row);
        assert_eq!(applied.derivation, EdgeDerivation::Resolution);
        assert_eq!(applied.target.revision, Some(release));
        assert!(applied.target.source.is_some());
        let other = std_record("rift://symbol/rust/std/path#Path");
        assert!(matches!(named.apply(&other), Cow::Borrowed(_)));
    }

    #[test]
    fn a_std_address_defined_in_alloc_keeps_the_asked_address_and_gets_the_defining_one() {
        let release = Revision::parse(RELEASE).expect("release");
        let at = (release.clone(), None);
        let vec = "rift://symbol/rust/std/vec#Vec";
        let alloc = "rift://symbol/rust/alloc/vec#Vec";
        let asked = BTreeSet::from([address(vec)]);
        let mut reads = answer(RELEASE, &[(vec, 1)]);
        let defined = address(alloc);
        reads.symbols[0].candidates[0].symbol.fqdn = defined.clone();
        let accepted = accepted_targets(reads, &asked, &at);
        assert_eq!(accepted.len(), 1);
        assert_eq!(
            (accepted[0].asked.as_str(), accepted[0].id.as_str()),
            (vec, alloc)
        );
        let mut named = StandardTargets::default();
        named.extend(&asked, &release, accepted);
        let row = std_record(vec);
        let applied = named.apply(&row);
        assert_eq!(applied.target.candidate.owner, defined);
        assert_eq!(applied.target.symbol, defined);
        assert_eq!(applied.target.revision, Some(release));
        assert_eq!(named.apply_owned(row.clone()), applied.into_owned());
        assert_eq!(named.definition_of(&address(vec)), Some(&defined));
        assert_eq!(named.definition_of(&address(READ_TO_STRING)), None);
    }

    #[tokio::test(start_paused = true)]
    async fn an_address_without_candidates_is_absent_and_stays_so_in_the_held_answers() {
        let release = Revision::parse(RELEASE).expect("release");
        let at = (release.clone(), None);
        let path = "rift://symbol/rust/std/path#Path";
        let asked = BTreeSet::from([address(READ_TO_STRING), address(path)]);
        let reads = answer(RELEASE, &[(READ_TO_STRING, 0), (path, 2)]);
        let absent = absent_targets(&reads, &asked, &at);
        assert_eq!(absent, BTreeSet::from([address(READ_TO_STRING)]));
        let other = answer("pkg:stdlib/rust@1.98.0", &[(READ_TO_STRING, 0)]);
        assert!(absent_targets(&other, &asked, &at).is_empty());

        let mut answers = StandardAnswers::default();
        let generation = 0;
        let now = tokio::time::Instant::now();
        let ttl = std::time::Duration::from_secs(30);
        for (text, miss) in [(READ_TO_STRING, Miss::Absent), (path, Miss::Refused)] {
            let key = (address(text), release.clone(), None);
            answers.miss(generation, key, miss, now, ttl);
        }
        let known = split_known(&mut answers, generation, &at, asked.clone());
        assert_eq!(known.absent, absent);
        assert!(known.asked.is_empty() && known.accepted.is_empty());
        tokio::time::advance(ttl).await;
        let known = split_known(&mut answers, generation, &at, asked);
        assert!(known.absent.is_empty());
        assert_eq!(known.asked.len(), 2);
    }

    #[test]
    fn a_passed_deadline_is_the_only_state_that_warns() {
        assert!(StandardTargets::default().warning().is_none());
        let late = StandardTargets {
            deadline_passed: true,
            ..StandardTargets::default()
        };
        assert!(matches!(
            late.warning(),
            Some(ReadWarning::EdgeCoverageMissing { .. })
        ));
        let row = std_record(READ_TO_STRING);
        assert!(matches!(late.apply(&row), Cow::Borrowed(_)));
    }

    #[test]
    fn an_exact_package_dependency_asks_without_a_target_revision() {
        let package = SymbolAddressNamespace::Package {
            manager: "cargo".to_owned(),
            registry: (),
            name: "serde".to_owned(),
        };
        let context = DependencyContext::default().with_requested(
            &[rift_protocol::dependencies::RequestedPackage {
                manager: "cargo".to_owned(),
                registry: Some("crates.io".to_owned()),
                name: "serde".to_owned(),
                version: Some("1.0.200".to_owned()),
            }],
            rift_dependency::PACKAGES_MAX,
        );
        let release = context
            .select_release(&package, None)
            .expect("selection")
            .expect("release");
        let target = "rift://symbol/rust/serde#from_str";
        let records = [record(target, None, "syntax")];
        let owners = BTreeMap::from([(address(target), package)]);
        let groups = name_only_groups(&records, &owners, &context, &registries());
        let served = rift_protocol::identity::Registry::default_for("cargo");
        assert_eq!(groups[&(release, served)].len(), 1);
    }

    #[test]
    fn a_package_of_a_registry_the_index_does_not_serve_is_never_asked() {
        let package = SymbolAddressNamespace::Package {
            manager: "cargo".to_owned(),
            registry: (),
            name: "private-lib".to_owned(),
        };
        let context = DependencyContext::default().with_requested(
            &[rift_protocol::dependencies::RequestedPackage {
                manager: "cargo".to_owned(),
                registry: Some("registry.example.test".to_owned()),
                name: "private-lib".to_owned(),
                version: Some("1.0.0".to_owned()),
            }],
            rift_dependency::PACKAGES_MAX,
        );
        let target = "rift://symbol/rust/private-lib#open";
        let records = [record(target, None, "syntax")];
        let owners = BTreeMap::from([(address(target), package)]);
        assert!(name_only_groups(&records, &owners, &context, &registries()).is_empty());
    }

    #[test]
    fn an_answer_from_another_registry_than_the_asked_one_is_refused() {
        let release = Revision::parse(RELEASE).expect("release");
        let asked = BTreeSet::from([address(READ_TO_STRING)]);
        let served = rift_protocol::identity::Registry::default_for("cargo");
        // The runtime answer names no registry, so an asked registry does not accept it.
        assert!(
            accepted_targets(
                answer(RELEASE, &[(READ_TO_STRING, 1)]),
                &asked,
                &(release, served)
            )
            .is_empty()
        );
    }
}
