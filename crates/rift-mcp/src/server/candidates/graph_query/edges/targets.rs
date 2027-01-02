//! Shared naming for package and runtime targets of every engine edge kind.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use rift_error::RiftError;
use rift_protocol::identity::{Registry, ReleaseOrigin, SymbolAddress, SymbolAddressNamespace};
use rift_protocol::mcp_edges::EdgeWarning;
use rift_protocol::mcp_symbol::{SymbolCandidateReads, SymbolsRequest};
use rift_protocol::occurrence::StoredOccurrence;
use rift_protocol::read::{EdgeDerivation, EdgeKind, ReadWarning, SourceUnitSpan, SymbolKind};
use rift_protocol::revision::Revision;
use rift_protocol::symbol_read::{SYMBOL_FQDNS_MAX, SymbolFqdns, SymbolUnavailableReason};
use rift_search::sparql::RevisionIri;
use rift_server::{CalleePackage, PackageCallee, ReadService};

use super::super::super::super::{ResolvedWorkspace, RiftMcp};
use super::super::exact::candidate_owner;
use super::super::installed::InstalledRecords;
use super::joined::{EngineTarget, EngineTargets, JoinedUses};
use super::retained::Record;
use super::{
    AdjacencyWalk, candidate_pages, candidate_request, candidate_symbol, coverage_failure,
};
use crate::global::answers::{Known, StandardAnswers, StandardKey, StandardTarget};
use crate::global::asks::{AskEnd, AskOutcome, RunningAsks, StandardAnswer};
use crate::global::unnamed::{LibraryNames, Unnamed, UnnamedTargets};
use crate::global::{FailureKind, GlobalState, RouteState, failure_state};

/// How long a walk waits for the global index to name the targets its engine found.
#[derive(Clone, Debug)]
pub(super) enum IndexWait {
    /// As long as the answer still waits for library names; installed sources then name the
    /// targets.
    Brief(Arc<LibraryNames>),
    /// The brief wait ended before the index answered.
    Cut,
    /// Until the walk ends.
    Whole,
}

impl IndexWait {
    /// The wait of a walk in the running answer: brief in an answer about the project.
    pub(super) fn of_running_answer() -> Self {
        LibraryNames::current().map_or(Self::Whole, Self::Brief)
    }

    /// How `request` of `client` ends in this wait, which ends at `walk_end` at the latest.
    /// `None` once a brief wait is over: that says nothing about the state of the index, so
    /// it is not recorded, and nothing is asked when none of the wait is left.
    async fn answer<T>(
        &self,
        client: &rift_cloud_client::GlobalClient,
        operation: &str,
        walk_end: tokio::time::Instant,
        request: impl Future<Output = Result<T, RiftError>>,
    ) -> Option<Result<T, RiftError>> {
        let Self::Brief(names) = self else {
            return Some(client.answer_by(walk_end, operation, request).await);
        };
        let wait = names.wait();
        if wait.is_over() {
            return None;
        }
        tokio::time::timeout_at(wait.end(walk_end), request)
            .await
            .ok()
    }
}

#[derive(Clone, Debug)]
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
            let (wait, walk_end) = (self.index_wait.clone(), self.index_end());
            let request = Box::pin(self.name_published_targets(callees, kind, lookup_details));
            match wait.answer(&client, "symbols", walk_end, request).await {
                Some(Ok(named)) => {
                    self.note_published(callees, &named);
                    return self.name_what_the_index_lacks(callees, named, kind).await;
                }
                Some(Err(error)) if is_index_failure(&error) => {
                    self.continue_without_index(&error);
                }
                Some(Err(error)) => return Err(error),
                None => self.cut_wait(),
            }
        }
        let named = self.capture_installed_targets(callees, kind).await?;
        if !matches!(self.index_wait, IndexWait::Cut) || named.iter().all(Option::is_some) {
            return Ok(named);
        }
        self.name_what_is_not_installed(callees, named, kind, lookup_details)
            .await
    }

    /// Asks the global index, with the whole wait of the walk, for the `callees` that `named`
    /// holds no target of. Without it an edge would be missing only because the brief wait
    /// ended.
    async fn name_what_is_not_installed(
        &mut self,
        callees: &[PackageCallee],
        mut named: Vec<Option<NamedTarget>>,
        kind: EdgeKind,
        lookup_details: bool,
    ) -> Result<Vec<Option<NamedTarget>>, RiftError> {
        self.index_wait = IndexWait::Whole;
        self.index_failed = false;
        self.use_installed = None;
        let (places, unnamed) = without_target(callees, &named);
        let found =
            Box::pin(self.name_package_targets_unreported(&unnamed, kind, lookup_details)).await?;
        for (place, target) in places.into_iter().zip(found) {
            named[place] = target;
        }
        Ok(named)
    }

    /// Notes what the global index named for `callees`, each declaration once.
    fn note_published(&mut self, callees: &[PackageCallee], named: &[Option<NamedTarget>]) {
        for (callee, target) in callees.iter().zip(named) {
            let Some((target, source)) = target
                .as_ref()
                .and_then(|target| Some((target, target.contribution.as_ref()?)))
            else {
                continue;
            };
            self.acquired
                .published
                .entry((target.id.clone(), source.clone()))
                .or_insert_with(|| (callee.clone(), target.clone()));
        }
    }

    /// The declarations the global index named in this walk, each with the installed file the
    /// engine found it in, for the next question. Each file is looked up once and none is
    /// analyzed. A declaration without a readable installed file is left out.
    pub(super) async fn published_records(&mut self) -> BTreeMap<SymbolAddress, Vec<Arc<Record>>> {
        let named = std::mem::take(&mut self.acquired.published);
        let Some((_, roots)) = self.local.as_ref().filter(|_| !named.is_empty()) else {
            return BTreeMap::new();
        };
        let (roots, tree) = (roots.clone(), self.server.root.clone());
        let read = self
            .server
            .lanes
            .read
            .run("installed files of published targets", move || {
                let mut files = BTreeMap::<String, Option<Arc<InstalledRecords>>>::new();
                let mut records = BTreeMap::<_, Vec<_>>::new();
                for (callee, target) in named.into_values() {
                    let Some(document) = callee.document() else {
                        continue;
                    };
                    let file = files
                        .entry(document.as_str().to_owned())
                        .or_insert_with(|| {
                            InstalledRecords::of_file(&callee, &roots, &tree).map(Arc::new)
                        });
                    let record = file.clone();
                    let record = record.and_then(|file| Record::published(callee, target, file));
                    if let Some(record) = record {
                        records
                            .entry(record.address.clone())
                            .or_default()
                            .push(Arc::new(record));
                    }
                }
                Ok(records)
            });
        read.await.unwrap_or_else(|error| {
            rift_tracing::debug!(
                component = "edges",
                %error,
                "the installed files of targets the global index named could not be read; the \
                 next question does not know these targets"
            );
            BTreeMap::new()
        })
    }

    /// Names from their installed sources the `callees` that `named`, the answer of the global
    /// index, holds no target of. The index knows the packages it collected, and the project
    /// can use any other. This asks the index nothing.
    async fn name_what_the_index_lacks(
        &mut self,
        callees: &[PackageCallee],
        mut named: Vec<Option<NamedTarget>>,
        kind: EdgeKind,
    ) -> Result<Vec<Option<NamedTarget>>, RiftError> {
        let (places, unnamed) = without_target(callees, &named);
        if unnamed.is_empty() {
            return Ok(named);
        }
        let found = self.capture_installed_targets(&unnamed, kind).await?;
        for (place, target) in places.into_iter().zip(found) {
            named[place] = target;
        }
        Ok(named)
    }

    /// When the walk stops waiting for the global index at the latest, so installed sources
    /// still name the targets before the read deadline.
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
                let request = client.capabilities();
                self.index_wait
                    .answer(&client, "getStats", self.index_end(), request)
                    .await
            }
            Err(error) => Some(Err(error)),
        };
        match answer {
            Some(Ok(capabilities)) => Some(capabilities),
            Some(Err(error)) => {
                self.continue_without_index(&error);
                None
            }
            None => {
                self.cut_wait();
                None
            }
        }
    }

    /// Names the package targets of the rest of this walk from their installed sources,
    /// because the brief wait of the answer is over.
    fn cut_wait(&mut self) {
        rift_tracing::debug!(
            component = "edges",
            "installed sources name the package targets: the global index had not answered"
        );
        self.index_wait = IndexWait::Cut;
        self.index_failed = true;
        self.use_installed = Some(true);
    }

    /// Names the package targets of the rest of this walk from their installed sources, as
    /// with global access off, after a request to the global index failed with `error`.
    fn continue_without_index(&mut self, error: &RiftError) {
        self.server.global.observe(failure_state(error));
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
        let kept = Arc::clone(&self.server.installed_analyses);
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
                        .target(&kept, callee, &roots, &tree, &configuration, &refusals)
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
            let identity = target.id().clone();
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
            named.push(Some(NamedTarget {
                id: identity.clone(),
                contribution: Some(target.target_source.clone()),
                revision: target.revision.clone(),
            }));
            match incumbent {
                None => {
                    self.acquired.installed.insert(identity, Arc::new(target));
                }
                Some(first) => {
                    let others = self.acquired.installed_witnesses.get(&identity);
                    let known = std::iter::once(first)
                        .chain(others.into_iter().flatten())
                        .any(|held| {
                            held.same_capture(&target) && held.target_source == target.target_source
                        });
                    if !known {
                        self.acquired
                            .installed_witnesses
                            .entry(identity)
                            .or_default()
                            .push(Arc::new(target));
                    }
                }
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

/// The `callees` that `named` holds no target of, after their places in it.
fn without_target(
    callees: &[PackageCallee],
    named: &[Option<NamedTarget>],
) -> (Vec<usize>, Vec<PackageCallee>) {
    callees
        .iter()
        .zip(named)
        .enumerate()
        .filter(|(_, (_, target))| target.is_none())
        .map(|(place, (callee, _))| (place, callee.clone()))
        .unzip()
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
    pub(in crate::server::candidates) publication: rift_protocol::context::PublicationAgreement,
    /// The release each asked address resolves at.
    releases: BTreeMap<SymbolAddress, Revision>,
    accepted: BTreeMap<(SymbolAddress, Revision), StandardTarget>,
    /// The read deadline passed before every request was answered.
    deadline_passed: bool,
    /// The asked addresses without an accepted declaration, with the cause.
    unnamed: UnnamedTargets,
    /// What kept standard library targets without a source, for the answer to say.
    library: Vec<EdgeWarning>,
    /// The uses where a language engine found the symbol the project names.
    joined: JoinedUses,
}

fn engine_definition(record: &StoredOccurrence) -> Option<SymbolAddress> {
    if record.provider == rift_protocol::read::EdgeProvider::Static
        || !matches!(
            record.target.revision.as_ref()?.owner()?,
            rift_protocol::identity::SymbolNamespace::Runtime { .. }
        )
    {
        return None;
    }
    rift_analysis::rust_standard_definition(&record.target.symbol)
}

impl StandardTargets {
    /// These targets, with the names of `records` joined to what `engine` found at their uses.
    pub(in crate::server::candidates) fn joined_with<'record>(
        mut self,
        engine: &EngineTargets,
        records: impl IntoIterator<Item = &'record StoredOccurrence>,
        owners: &TargetOwners,
        context: &rift_dependency::DependencyContext,
    ) -> Self {
        self.joined = JoinedUses::of(records, engine, owners, context);
        self
    }

    /// `record` with the accepted declaration as its target, resolved at the release the
    /// index answered; any other record unchanged.
    pub(super) fn apply<'record>(
        &self,
        record: &'record StoredOccurrence,
    ) -> Cow<'record, StoredOccurrence> {
        let is_named = !self.joined.conflicts_with(record)
            && (self.accepted(record).is_some()
                || self.found_for(record).is_some()
                || engine_definition(record).is_some());
        if is_named {
            Cow::Owned(self.apply_owned(record.clone()))
        } else {
            Cow::Borrowed(record)
        }
    }

    /// `record` with the accepted declaration as its target, in place.
    /// A use whose engine targets exclude the joined declaration keeps its syntax record.
    pub(in crate::server::candidates) fn apply_owned(
        &self,
        mut record: StoredOccurrence,
    ) -> StoredOccurrence {
        if self.joined.conflicts_with(&record) {
            return record;
        }
        if let Some(defined) = engine_definition(&record)
            && let Ok(candidate) = rift_provider::release_candidate(&defined)
        {
            record.target.candidate = candidate;
            record.target.symbol = defined;
        }
        let found = self.found_for(&record);
        let accepted = self
            .accepted(&record)
            .filter(|target| found.is_none_or(|found| found.symbol == target.id));
        if let Some(target) = accepted {
            Self::name(&mut record, target);
        } else if let Some(found) = found
            && let Ok(candidate) = rift_provider::release_candidate(&found.symbol)
        {
            record.target.candidate = candidate;
            record.target.symbol = found.symbol.clone();
            record.target.revision = Some(found.revision.clone());
            record.target.source.clone_from(&found.source);
            record.derivation = EdgeDerivation::Resolution;
        }
        record
    }

    /// What a language engine found for the name `record` has by syntax alone.
    fn found_for(&self, record: &StoredOccurrence) -> Option<&EngineTarget> {
        is_name_only(record)
            .then(|| self.joined.declaration_of(&record.target.candidate.owner))
            .flatten()
    }

    /// `record` under the name the project writes at its use, when a language engine found
    /// the same symbol there; any other record unchanged.
    pub(in crate::server::candidates) fn write_as_project(
        &self,
        mut record: StoredOccurrence,
    ) -> StoredOccurrence {
        self.joined.write_as_project(&mut record);
        record
    }

    /// Whether [`Self::write_as_project`] leaves every record unchanged.
    pub(in crate::server::candidates) fn joins_none(&self) -> bool {
        self.joined.is_empty()
    }

    /// The declaration to show for the library name `written`, with its place in a release
    /// when the index accepted that declaration.
    pub(in crate::server::candidates) fn shown_for(
        &self,
        written: &SymbolAddress,
    ) -> Option<(SymbolAddress, Option<ReleasePlace>)> {
        let accepted = self.declaration_of(written);
        let symbol = match self.joined.declaration_of(written) {
            Some(found) => &found.symbol,
            None => &accepted?.id,
        };
        let place = accepted
            .filter(|target| &target.id == symbol)
            .and_then(StandardTarget::place);
        Some((symbol.clone(), place))
    }

    /// Where the accepted declaration that defines `symbol` is, when one was accepted.
    pub(in crate::server::candidates) fn place_of(
        &self,
        symbol: &SymbolAddress,
    ) -> Option<ReleasePlace> {
        self.accepted
            .values()
            .find(|target| &target.id == symbol)?
            .place()
    }

    /// The accepted declaration that `asked` names.
    fn declaration_of(&self, asked: &SymbolAddress) -> Option<&StandardTarget> {
        let release = self.releases.get(asked)?;
        self.accepted.get(&(asked.clone(), release.clone()))
    }

    /// Selects the defining endpoint and retains the address used to find
    /// incoming calls in the project.
    pub(in crate::server::candidates) fn select_flow_end(
        &self,
        end: &mut rift_protocol::mcp_flows::FlowEndpoint,
    ) -> Option<SymbolAddress> {
        let rift_protocol::mcp_flows::FlowEndpoint::Symbol(symbol) = end else {
            return None;
        };
        let defined = self.definition_of(symbol)?.clone();
        Some(std::mem::replace(symbol, defined))
    }

    /// The address of the accepted declaration that defines `asked`, such as the one in
    /// `alloc` for a `std` address.
    pub(in crate::server::candidates) fn definition_of(
        &self,
        asked: &SymbolAddress,
    ) -> Option<&SymbolAddress> {
        self.joined
            .declaration_of(asked)
            .map(|target| &target.symbol)
            .or_else(|| self.declaration_of(asked).map(|target| &target.id))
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
        self.declaration_of(asked)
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

    /// Goes without the names of `addresses` because of `cause`.
    fn leave(&mut self, addresses: impl IntoIterator<Item = SymbolAddress>, cause: Unnamed) {
        self.unnamed
            .extend(addresses.into_iter().map(|address| (address, cause)));
    }

    /// Ends the read at its deadline with `addresses` unanswered.
    fn leave_at_deadline(&mut self, addresses: BTreeSet<SymbolAddress>) {
        rift_tracing::debug!(
            component = "edges",
            asked = addresses.len(),
            accepted = 0_usize,
            "standard library request passed the read deadline"
        );
        self.deadline_passed = true;
        let timed_out = RouteState::Unavailable {
            kind: FailureKind::Api,
            class: rift_protocol::read::GlobalFailureClass::Timeout,
        };
        self.leave(addresses, Unnamed::Failed(timed_out));
    }

    /// Takes from `addresses` those the running answer already goes without, so its reads show
    /// one symbol in one way.
    fn leave_out_again(&mut self, names: &LibraryNames, addresses: &mut BTreeSet<SymbolAddress>) {
        addresses.retain(|address| {
            let left_out = names.left_out(address);
            if let Some(cause) = left_out {
                self.unnamed.insert(address.clone(), cause);
            }
            left_out.is_none()
        });
    }

    /// Takes the declarations of `answer` for the addresses `asked` at `release`. An answer of
    /// another publication than the earlier ones names nothing.
    fn accept(
        &mut self,
        (asked, release): (&BTreeSet<SymbolAddress>, &Revision),
        answer: &StandardAnswer,
        publication: &mut rift_protocol::context::PublicationAgreement,
    ) {
        if publication.observe(&answer.evidence).is_ok() {
            self.extend(asked, release, answer.accepted.clone());
        }
        let undeclared = asked
            .iter()
            .filter(|address| {
                !self
                    .accepted
                    .contains_key(&((*address).clone(), release.clone()))
            })
            .cloned()
            .collect::<Vec<_>>();
        self.leave(undeclared, Unnamed::Undeclared);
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
pub(super) fn is_name_only(record: &StoredOccurrence) -> bool {
    names_by_syntax(
        record.derivation,
        record.target.source.as_ref(),
        &record.kinds,
    )
}

/// [`is_name_only`] for a use given by its `derivation`, its target `source` and its `kinds`.
pub(in crate::server::candidates) fn names_by_syntax(
    derivation: EdgeDerivation,
    source: Option<&rift_protocol::identity::SourceAddress>,
    kinds: &[EdgeKind],
) -> bool {
    derivation == EdgeDerivation::Syntax
        && source.is_none()
        && kinds.iter().any(|kind| {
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
fn library_warning(state: RouteState, targets: u64) -> Option<EdgeWarning> {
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

/// The warnings for the targets among `unnamed`: one for each state a request for standard
/// library targets failed in, and one for all library targets the global index had not
/// answered.
fn library_warnings(unnamed: &UnnamedTargets, owners: &TargetOwners) -> Vec<EdgeWarning> {
    let mut failed = Vec::<(RouteState, u64)>::new();
    let mut pending = 0_u64;
    for (address, cause) in unnamed {
        match cause {
            Unnamed::Undeclared => {}
            Unnamed::Pending => pending += 1,
            Unnamed::Failed(_) if !is_library(owners, address) => {}
            Unnamed::Failed(state) => match failed.iter_mut().find(|(held, _)| held == state) {
                Some((_, targets)) => *targets += 1,
                None => failed.push((*state, 1)),
            },
        }
    }
    let pending = (pending > 0).then_some(EdgeWarning::GlobalAnswerPending { targets: pending });
    failed
        .into_iter()
        .filter_map(|(state, targets)| library_warning(state, targets))
        .chain(pending)
        .collect()
}

/// `addresses` by what the server holds for them. An address the index gave no accepted answer
/// for is in none of the parts.
#[derive(Debug, Default)]
struct KnownTargets {
    /// Nothing is held: the server must ask.
    asked: Vec<SymbolAddress>,
    accepted: Vec<StandardTarget>,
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
            Known::Missing => {}
            Known::Unknown => known.asked.push(address),
        }
    }
    known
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
            id: if matches!(
                owner,
                rift_protocol::identity::SymbolNamespace::Runtime { .. }
            ) {
                rift_analysis::rust_standard_definition(&candidate.symbol.fqdn)
                    .unwrap_or_else(|| candidate.symbol.fqdn.clone())
            } else {
                candidate.symbol.fqdn.clone()
            },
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

impl StandardTarget {
    /// Where the declaration is; none when it is in no file.
    pub(in crate::server::candidates) fn place(&self) -> Option<ReleasePlace> {
        let rift_protocol::identity::SourceTarget::Path(path) = self.source.target() else {
            return None;
        };
        Some(ReleasePlace {
            path: path.clone(),
            line: self.line,
            release: self.revision.release_name()?,
        })
    }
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
                .filter_map(|target| Some((target.source.clone(), target.place()?)))
                .collect()
        })
    }

    /// The standard library and package targets the global index names for the name-only
    /// uses a flows read walks. A flow to a symbol the project holds needs none, so that read
    /// sends no request.
    ///
    /// # Errors
    /// Refuses with `read_flows_bound` when `deadline` comes before every use is read: the
    /// targets of the rest have no name, so a walk could miss its end.
    pub(in crate::server::candidates) async fn standard_targets_of_flows(
        &self,
        resolved: &ResolvedWorkspace,
        params: &rift_protocol::mcp_flows::FlowsToolParams,
        claims: &rift_index::ProviderClaims,
        deadline: tokio::time::Instant,
        open: Option<rift_protocol::read::TraversalDirection>,
        budget: rift_provider::traversal::FlowBudget,
    ) -> Result<StandardTargets, RiftError> {
        let reads = Arc::clone(&resolved.published.reads);
        let index = reads.workspace_index_handle();
        let prepare = crate::blocking::flow_uses(index, deadline.into_std(), params);
        let ends_at = Some(deadline.into_std());
        budget
            .charge(
                rift_protocol::retained_bytes(&claims.rows)
                    .saturating_add(std::mem::size_of_val(claims.rows.as_slice())),
            )
            .map_err(|_| ReadService::flow_bound(params, ends_at))?;
        let (request, claims) = (params.clone(), claims.clone());
        let found = self
            .lanes
            .read
            .run_prepared_while_awaited("flow name-only uses", prepare, move |_| {
                Ok(reads
                    .flow_uses_for(&request, &claims, ends_at, open, budget)
                    .map(|uses| {
                        let owners = reads.external_target_owners_of(&uses);
                        (uses, owners)
                    }))
            })
            .await?;
        let (records, owners) = match found {
            Ok(found) => found,
            Err(SymbolUnavailableReason::ResultBound) => {
                return Err(ReadService::flow_bound(params, ends_at));
            }
            // The walk reads the same endpoints and names what is wrong with them.
            Err(_) => return Ok(StandardTargets::default()),
        };
        let engine = EngineTargets::of_flow_records(&records);
        Ok(self
            .standard_targets_of_uses(resolved, &records, &owners, deadline)
            .await
            .joined_with(
                &engine,
                &records,
                &owners,
                resolved.published.reads.dependency_context(),
            ))
    }

    /// The standard library and package targets the global index names for the name-only
    /// uses among `records`.
    pub(in crate::server::candidates) async fn standard_targets_of_uses<'record>(
        &self,
        resolved: &ResolvedWorkspace,
        records: impl IntoIterator<Item = &'record StoredOccurrence>,
        owners: &TargetOwners,
        deadline: tokio::time::Instant,
    ) -> StandardTargets {
        if !resolved
            .published
            .configuration
            .global_configuration()
            .enabled
        {
            let targets = u64::try_from(library_targets(records, owners).len()).unwrap_or(u64::MAX);
            return StandardTargets {
                library: library_warning(RouteState::Disabled, targets)
                    .into_iter()
                    .collect(),
                ..StandardTargets::default()
            };
        }
        let mut publication = rift_protocol::context::PublicationAgreement::Unread;
        let mut named = self
            .name_standard_targets(resolved, records, owners, &mut publication, deadline)
            .await;
        named.publication = publication;
        named.library = library_warnings(&named.unnamed, owners);
        named
    }

    /// Asks the global index for the declarations of targets that analysis named by syntax
    /// alone. Answers the server already holds are not asked again.
    ///
    /// In an answer about the project the requests go on after it, and it waits for them as
    /// [`LibraryNames`] says. Any other read ends its requests at `deadline`. A target whose
    /// request fails or does not finish in time stays unnamed.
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
        let mut groups = name_only_groups(records, owners, context, &configuration.registries);
        let library = LibraryNames::current();
        if let Some(library) = &library {
            for addresses in groups.values_mut() {
                named.leave_out_again(library, addresses);
            }
            groups.retain(|_, addresses| !addresses.is_empty());
        }
        if !groups.is_empty()
            && let Some((asker, batches)) = self
                .open_standard_batches(&configuration, context, groups, &mut named)
                .await
        {
            match &library {
                Some(library) => {
                    let wait = library.wait();
                    self.name_beside_answer(
                        &asker,
                        batches,
                        (wait.end(deadline), deadline),
                        publication,
                        &mut named,
                    )
                    .await;
                }
                None => {
                    self.name_by_deadline(&asker, batches, deadline, publication, &mut named)
                        .await;
                }
            }
        }
        if let Some(library) = library {
            library.leave_out(&named.unnamed);
        }
        named
    }

    /// The requests for the addresses of `groups` the server holds no answer for, with the
    /// client that sends them; held answers go to `named`. `None` when nothing is to be asked
    /// or no client can ask.
    async fn open_standard_batches(
        &self,
        configuration: &rift_protocol::configuration::GlobalConfiguration,
        context: &rift_dependency::DependencyContext,
        groups: BTreeMap<AskedRelease, BTreeSet<SymbolAddress>>,
        named: &mut StandardTargets,
    ) -> Option<(StandardAsker, Vec<StandardBatch>)> {
        // The client comes before any held answer: a replaced endpoint or credential forgets
        // its answers first.
        let (slot, generation) = match self.global.client_generation(configuration).await {
            Ok(slot) => slot,
            Err(error) => {
                rift_tracing::debug!(component = "edges", %error, "standard library targets stay unnamed");
                let cause = Unnamed::Failed(failure_state(&error));
                named.leave(groups.into_values().flatten(), cause);
                return None;
            }
        };
        let mut batches = Vec::new();
        for (asked_release, addresses) in groups {
            let known = self.global.with_standard_answers(|answers| {
                split_known(answers, generation, &asked_release, addresses.clone())
            });
            let held = known
                .accepted
                .iter()
                .map(|target| target.asked.clone())
                .collect::<BTreeSet<_>>();
            let undeclared = addresses
                .into_iter()
                .filter(|address| !held.contains(address) && !known.asked.contains(address));
            named.leave(undeclared, Unnamed::Undeclared);
            named.extend(&held, &asked_release.0, known.accepted);
            batches.extend(
                known
                    .asked
                    .chunks(SYMBOL_FQDNS_MAX)
                    .filter_map(|addresses| StandardBatch::of(&asked_release, addresses)),
            );
        }
        if batches.is_empty() {
            return None;
        }
        match crate::global::served_client(&slot, context, &configuration.registries) {
            Ok(client) => {
                let failure_ttl = Duration::from_millis(configuration.failure_ttl.milliseconds());
                let asker = StandardAsker {
                    client,
                    generation,
                    failure_ttl,
                };
                Some((asker, batches))
            }
            Err(error) => {
                rift_tracing::debug!(component = "edges", %error, "standard library targets stay unnamed");
                let cause = Unnamed::Failed(failure_state(&error));
                named.leave(batches.into_iter().flat_map(|batch| batch.asked), cause);
                None
            }
        }
    }

    /// Sends `batches` one after the other until `deadline`, which ends the running one.
    async fn name_by_deadline(
        &self,
        asker: &StandardAsker,
        batches: Vec<StandardBatch>,
        deadline: tokio::time::Instant,
        publication: &mut rift_protocol::context::PublicationAgreement,
        named: &mut StandardTargets,
    ) {
        let mut batches = batches.into_iter();
        while let Some(batch) = batches.next() {
            let request = batch.ask(&asker.client);
            let answered = asker.client.answer_by(deadline, "symbols", request).await;
            match asker.settle(&self.global, &batch, answered) {
                AskEnd::Answered(answer) => {
                    named.accept((&batch.asked, &batch.asked_release.0), &answer, publication);
                }
                AskEnd::Failed(_) if tokio::time::Instant::now() >= deadline => {
                    let mut unanswered = batch.asked;
                    unanswered.extend(batches.flat_map(|batch| batch.asked));
                    named.leave_at_deadline(unanswered);
                    return;
                }
                AskEnd::Failed(state) => named.leave(batch.asked, Unnamed::Failed(state)),
            }
        }
    }

    /// Sends `batches` in requests that go on after the answer, and takes what they return
    /// until `wait_end`. A name another answer already asks for joins that request.
    async fn name_beside_answer(
        &self,
        asker: &StandardAsker,
        batches: Vec<StandardBatch>,
        (wait_end, deadline): (tokio::time::Instant, tokio::time::Instant),
        publication: &mut rift_protocol::context::PublicationAgreement,
        named: &mut StandardTargets,
    ) {
        let waits = self.global.with_running_asks(|asks| {
            asks.forget_ended();
            batches
                .into_iter()
                .flat_map(|batch| self.standard_waits(asks, asker, batch))
                .collect::<Vec<_>>()
        });
        for wait in waits {
            match wait.outcome.ended_by(wait_end).await {
                Some(AskEnd::Answered(answer)) => {
                    named.accept((&wait.asked, &wait.release), &answer, publication);
                }
                Some(AskEnd::Failed(state)) => named.leave(wait.asked, Unnamed::Failed(state)),
                None => {
                    named.deadline_passed |= tokio::time::Instant::now() >= deadline;
                    named.leave(wait.asked, Unnamed::Pending);
                }
            }
        }
    }

    /// The requests that answer `batch`: the open ones of its names, and a new one for the
    /// rest.
    fn standard_waits(
        &self,
        asks: &mut RunningAsks,
        asker: &StandardAsker,
        batch: StandardBatch,
    ) -> Vec<StandardWait> {
        let release = batch.asked_release.0.clone();
        let mut waits = Vec::new();
        let mut unasked = Vec::new();
        for address in batch.asked {
            let key = standard_key(&batch.asked_release, &address);
            if let Some(outcome) = asks.outcome_of(asker.generation, &key) {
                waits.push(StandardWait {
                    asked: BTreeSet::from([address]),
                    release: release.clone(),
                    outcome: OpenAsk(Some(outcome)),
                });
            } else {
                unasked.push(address);
            }
        }
        if let Some(batch) = StandardBatch::of(&batch.asked_release, &unasked) {
            let requested = batch.asked.clone();
            let keys = unasked
                .iter()
                .map(|address| standard_key(&batch.asked_release, address))
                .collect::<Vec<_>>();
            let global = Arc::downgrade(&self.global);
            let ask = asker.clone().ask_beside_answer(global, batch);
            waits.push(StandardWait {
                asked: requested,
                release,
                outcome: OpenAsk(asks.start(asker.generation, keys, ask)),
            });
        }
        waits
    }
}

/// What the server's memory of the global index keeps the answer for `address` under.
fn standard_key((release, registry): &AskedRelease, address: &SymbolAddress) -> StandardKey {
    (address.clone(), release.clone(), registry.clone())
}

/// One request for declarations: at most [`SYMBOL_FQDNS_MAX`] addresses at one release.
struct StandardBatch {
    asked_release: AskedRelease,
    asked: BTreeSet<SymbolAddress>,
    request: SymbolsRequest,
}

impl StandardBatch {
    /// The request for `addresses`; `None` for a list one request cannot name.
    fn of(asked_release: &AskedRelease, addresses: &[SymbolAddress]) -> Option<Self> {
        let fqdn = SymbolFqdns::new(addresses.to_vec()).ok()?;
        Some(Self {
            asked_release: asked_release.clone(),
            asked: addresses.iter().cloned().collect(),
            request: SymbolsRequest {
                fqdn,
                ..candidate_request(addresses.first()?, &asked_release.0, None)
            },
        })
    }

    /// Sends the request through `client` and keeps the declarations the answer establishes.
    async fn ask(
        &self,
        client: &rift_cloud_client::GlobalClient,
    ) -> Result<StandardAnswer, RiftError> {
        let answer = client.symbols_with_evidence(&self.request).await?;
        Ok(StandardAnswer {
            evidence: answer.evidence,
            accepted: accepted_targets(answer.value, &self.asked, &self.asked_release),
        })
    }
}

/// The client that asks for library names, and how long the server remembers a name the index
/// does not give.
#[derive(Clone)]
struct StandardAsker {
    client: rift_cloud_client::GlobalClient,
    /// The generation of the client: an answer to a replaced one is not kept.
    generation: u64,
    failure_ttl: Duration,
}

impl StandardAsker {
    /// Records how the request for `batch` ended, and keeps its answer for later reads.
    fn settle(
        &self,
        global: &GlobalState,
        batch: &StandardBatch,
        answered: Result<StandardAnswer, RiftError>,
    ) -> AskEnd {
        let state = answered
            .as_ref()
            .map_or_else(failure_state, |_| RouteState::Available);
        // The end of a request to a replaced endpoint says nothing about the current one.
        if global.with_standard_answers(|answers| answers.is_current(self.generation)) {
            global.observe(state);
        }
        match answered {
            Ok(answer) => {
                rift_tracing::debug!(
                    component = "edges",
                    asked = batch.asked.len(),
                    accepted = answer.accepted.len(),
                    "standard library targets"
                );
                global.remember_standard_answers(
                    self.generation,
                    &batch.asked_release,
                    &batch.asked,
                    &answer.accepted,
                    self.failure_ttl,
                );
                AskEnd::Answered(Arc::new(answer))
            }
            Err(error) => {
                rift_tracing::debug!(component = "edges", %error, "standard library request failed");
                AskEnd::Failed(state)
            }
        }
    }

    /// Asks for `batch` within the limits of the client alone. `None` when the server ended
    /// meanwhile.
    async fn ask_beside_answer(
        self,
        global: Weak<GlobalState>,
        batch: StandardBatch,
    ) -> Option<AskEnd> {
        let answered = batch.ask(&self.client).await;
        let global = global.upgrade()?;
        Some(self.settle(&global, &batch, answered))
    }
}

/// The addresses an answer waits for, with the request that asks for them.
struct StandardWait {
    asked: BTreeSet<SymbolAddress>,
    release: Revision,
    outcome: OpenAsk,
}

/// An open request; none when too many were open to start it.
struct OpenAsk(Option<AskOutcome>);

impl OpenAsk {
    /// How the request ended, when it does so by `end`.
    async fn ended_by(self, end: tokio::time::Instant) -> Option<AskEnd> {
        let mut outcome = self.0?;
        let ended = tokio::time::timeout_at(end, outcome.wait_for(Option::is_some)).await;
        ended.ok()?.ok()?.clone()
    }
}

#[cfg(test)]
mod tests {
    use rift_dependency::{DependencyContext, StandardLibraryAnswer};
    use rift_protocol::dependencies::{PackageAvailability, PackageContextEntry, PackageSelector};
    use rift_protocol::occurrence::OccurrenceTarget;
    use serde_json::json;

    use super::*;
    use crate::global::unnamed::LIBRARY_NAMES_WAIT;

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
        use rift_protocol::mcp_flows::FlowEndpoint;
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
        let mut endpoint = FlowEndpoint::Symbol(address(vec));
        assert_eq!(named.select_flow_end(&mut endpoint), Some(address(vec)));
        assert!(matches!(endpoint,FlowEndpoint::Symbol(symbol) if symbol==defined));
        let mut other = FlowEndpoint::Symbol(address(READ_TO_STRING));
        assert_eq!(named.select_flow_end(&mut other), None);
        assert!(matches!(other,FlowEndpoint::Symbol(symbol) if symbol==address(READ_TO_STRING)));
    }

    #[test]
    fn engine_and_release_answers_for_std_use_the_prelude_definition() {
        let written = "rift://symbol/rust/std/vec#Vec/new";
        let defined = address("rift://symbol/rust/alloc/vec#Vec/new");
        for path in [
            "rift://symbol/rust/std/prelude/v1#Vec/new",
            "rift://symbol/rust/std/prelude/other#Vec/new",
            "rift://symbol/rust/std/vec/Vec#new",
            "rift://symbol/rust/std/io#Result",
        ] {
            let mut row = record(path, Some(RELEASE), "resolution");
            row.provider = rift_protocol::read::EdgeProvider::Engine;
            let expected = if path.contains("/v1#") {
                defined.clone()
            } else {
                address(path)
            };
            assert_eq!(
                StandardTargets::default().apply(&row).target.symbol,
                expected
            );
        }
        let mut row = record(written, Some(RELEASE), "resolution");
        row.provider = rift_protocol::read::EdgeProvider::Engine;
        let mut named = StandardTargets::default();
        assert_eq!(named.apply(&row).target.symbol, defined);
        assert_eq!(named.apply_owned(row).target.candidate.owner, defined);
        let release = Revision::parse(RELEASE).expect("release");
        let asked = BTreeSet::from([address(written)]);
        let accepted = accepted_targets(
            answer(RELEASE, &[(written, 1)]),
            &asked,
            &(release.clone(), None),
        );
        named.extend(&asked, &release, accepted);
        assert_eq!(named.definition_of(&address(written)), Some(&defined));
    }

    /// The address shown for a name is the one the engine found, whatever the index answers;
    /// the index adds the place of the same declaration.
    #[test]
    fn a_joined_name_shows_the_declaration_the_engine_found() {
        let release = Revision::parse(RELEASE).expect("release");
        let core = "rift://symbol/rust/core/fs#read_to_string";
        let mut engine = record(core, Some(RELEASE), "resolution");
        engine.provider = rift_protocol::read::EdgeProvider::Engine;
        let records = [std_record(READ_TO_STRING), engine];
        let asked = BTreeSet::from([address(READ_TO_STRING)]);
        for (defined, has_place) in [
            (None, false),
            (Some(core), true),
            (Some(READ_TO_STRING), false),
        ] {
            let mut named = StandardTargets::default();
            if let Some(defined) = defined {
                let mut reads = answer(RELEASE, &[(READ_TO_STRING, 1)]);
                reads.symbols[0].candidates[0].symbol.fqdn = address(defined);
                let accepted = accepted_targets(reads, &asked, &(release.clone(), None));
                named.extend(&asked, &release, accepted);
            }
            let named = named.joined_with(
                &EngineTargets::of_records(&records),
                &records,
                &owners(&records),
                &exact(),
            );
            let (symbol, place) = named.shown_for(&address(READ_TO_STRING)).expect("joined");
            assert_eq!(symbol.as_str(), core, "{defined:?}");
            assert_eq!(place.is_some(), has_place, "{defined:?}");
            assert_eq!(named.apply(&records[0]).target.symbol, address(core));
            assert_eq!(
                named.definition_of(&address(READ_TO_STRING)),
                Some(&address(core)),
            );
        }
    }

    #[test]
    fn flow_calls_join_engine_references_at_the_same_occurrence() {
        let core = "rift://symbol/rust/core/fs#read_to_string";
        let mut written = std_record(READ_TO_STRING);
        written.key = "10-20".to_owned();
        let mut engine = record(core, Some(RELEASE), "resolution");
        engine.provider = rift_protocol::read::EdgeProvider::Engine;
        engine.kind = rift_protocol::read::ExactKind("references".to_owned());
        engine.kinds = vec![EdgeKind::References];
        engine.key = written.key.clone();
        engine.source = engine
            .source
            .with_range(rift_protocol::read::TextRange { start: 10, end: 28 })
            .expect("whole call");
        let records = [written, engine];
        let named = StandardTargets::default().joined_with(
            &EngineTargets::of_flow_records(&records),
            &records,
            &owners(&records),
            &exact(),
        );
        assert_eq!(
            named.definition_of(&address(READ_TO_STRING)),
            Some(&address(core))
        );
        assert_eq!(named.apply(&records[0]).target.symbol, address(core));
        let edges = StandardTargets::default().joined_with(
            &EngineTargets::of_records(&records),
            &records,
            &owners(&records),
            &exact(),
        );
        assert!(edges.joins_none());
    }

    /// Runs the actual flow walk over one occurrence, with no global index.
    fn walk_occurrence(
        records: Vec<StoredOccurrence>,
        target: &OccurrenceTarget,
    ) -> rift_provider::traversal::FlowWalk {
        use rift_provider::traversal::{
            FlowEnd, FlowEvidence, FlowFilter, FlowWalkLimits, VisitClaims,
        };
        struct Claims(Option<Vec<StoredOccurrence>>);
        impl FlowEvidence for Claims {
            fn claims(
                &mut self,
                _visit: &OccurrenceTarget,
                _: rift_protocol::search::TraversalDirection,
            ) -> Result<VisitClaims, SymbolUnavailableReason> {
                Ok(VisitClaims {
                    records: self.0.take().unwrap_or_default(),
                    complete: true,
                    ..VisitClaims::default()
                })
            }
        }
        let owner = records[0].owner.as_ref().expect("caller");
        let start = OccurrenceTarget {
            candidate: owner.candidate.clone(),
            symbol: owner.symbol.clone(),
            source: Some(owner.source.clone()),
            revision: None,
            scope: None,
        };
        let end = FlowEnd {
            candidates: BTreeSet::from([target.candidate.clone()]),
            ..FlowEnd::default()
        };
        rift_provider::traversal::walk(
            vec![start],
            &end,
            &mut Claims(Some(records)),
            FlowWalkLimits {
                flows_max: 10,
                skip: 0,
            },
            &FlowFilter::outgoing(),
            None,
        )
        .expect("flow walk")
    }

    #[test]
    fn a_joined_name_stays_unchanged_where_an_engine_found_another_item() {
        let core = "rift://symbol/rust/core/fs#read_to_string";
        for other in [
            "rift://symbol/rust/core/fs#read",
            "rift://symbol/rust/app/config#read",
        ] {
            let mut first = record(core, Some(RELEASE), "resolution");
            first.provider = rift_protocol::read::EdgeProvider::Engine;
            let release = if other.contains("/core/") {
                Some(RELEASE)
            } else {
                None
            };
            let mut second = record(other, release, "resolution");
            second.provider = rift_protocol::read::EdgeProvider::Engine;
            second.key = "use:30".to_owned();
            let mut written = std_record(READ_TO_STRING);
            written.key = second.key.clone();
            let records = [std_record(READ_TO_STRING), first, written, second];
            let named = StandardTargets::default().joined_with(
                &EngineTargets::of_records(&records),
                &records,
                &owners(&records),
                &exact(),
            );
            assert_eq!(
                named.definition_of(&address(READ_TO_STRING)),
                Some(&address(core))
            );
            assert_eq!(named.apply(&records[0]).target.symbol, address(core));
            assert_eq!(named.apply(&records[2]).as_ref(), &records[2]);
            assert_eq!(named.apply_owned(records[2].clone()), records[2]);
            assert_eq!(named.apply_owned(records[3].clone()), records[3]);
            let walked = walk_occurrence(
                records[2..]
                    .iter()
                    .cloned()
                    .map(|record| named.apply_owned(record))
                    .collect(),
                &records[3].target,
            );
            assert!(walked.flows.is_empty(), "{walked:?}");
            assert_eq!(walked.stopped.len(), 1, "{walked:?}");
            assert_eq!(walked.stopped[0].claims, records[2..]);
            // A separate occurrence of the engine declaration still answers.
            let independent = walk_occurrence(vec![records[3].clone()], &records[3].target);
            assert_eq!(independent.flows.len(), 1, "{independent:?}");
            assert_eq!(
                independent.flows[0].last().expect("end").visit,
                records[3].target
            );
            let flow_names = StandardTargets::default().joined_with(
                &EngineTargets::of_flow_records(&records),
                &records,
                &owners(&records),
                &exact(),
            );
            for target in [&records[1].target, &records[2].target, &records[3].target] {
                let walked = walk_occurrence(
                    records[2..]
                        .iter()
                        .cloned()
                        .map(|record| flow_names.apply_owned(record))
                        .collect(),
                    target,
                );
                assert!(walked.flows.is_empty(), "{walked:?}");
                assert_eq!(walked.stopped.len(), 1, "{walked:?}");
            }
            let mut agreeing = records[1].clone();
            agreeing.key = records[2].key.clone();
            let records = [records.to_vec(), vec![agreeing]].concat();
            let mut named = StandardTargets::default().joined_with(
                &EngineTargets::of_records(&records),
                &records,
                &owners(&records),
                &exact(),
            );
            let release = Revision::parse(RELEASE).expect("release");
            let asked = BTreeSet::from([address(READ_TO_STRING)]);
            let mut reads = answer(RELEASE, &[(READ_TO_STRING, 1)]);
            reads.symbols[0].candidates[0].symbol.fqdn = address(core);
            named.extend(
                &asked,
                &release,
                accepted_targets(reads, &asked, &(release.clone(), None)),
            );
            assert_eq!(named.apply(&records[2]).target.symbol, address(core));
            assert_eq!(
                named.apply_owned(records[2].clone()).target.symbol,
                address(core)
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_address_without_an_accepted_answer_is_asked_again_after_the_failure_lifetime() {
        let release = Revision::parse(RELEASE).expect("release");
        let at = (release.clone(), None);
        let asked = BTreeSet::from([address(READ_TO_STRING)]);
        let mut answers = StandardAnswers::default();
        let generation = 0;
        let now = tokio::time::Instant::now();
        let ttl = std::time::Duration::from_secs(30);
        let key = (address(READ_TO_STRING), release, None);
        answers.miss(generation, key, now, ttl);
        let known = split_known(&mut answers, generation, &at, asked.clone());
        assert!(known.asked.is_empty() && known.accepted.is_empty());
        tokio::time::advance(ttl).await;
        let known = split_known(&mut answers, generation, &at, asked);
        assert_eq!(known.asked, [address(READ_TO_STRING)]);
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_stops_waiting_for_an_open_request_after_the_brief_wait() {
        let begun = tokio::time::Instant::now();
        let deadline = begun + Duration::from_secs(10);
        let (ended, outcome) = tokio::sync::watch::channel(None);
        let names = LibraryNames::brief();
        for _read in 0..3 {
            let open = OpenAsk(Some(outcome.clone()));
            let wait = names.wait();
            assert!(open.ended_by(wait.end(deadline)).await.is_none());
            assert_eq!(begun.elapsed(), LIBRARY_NAMES_WAIT);
        }
        ended.send_replace(Some(AskEnd::Failed(RouteState::Disabled)));
        let open = OpenAsk(Some(outcome));
        let wait = names.wait();
        assert!(matches!(
            open.ended_by(wait.end(deadline)).await,
            Some(AskEnd::Failed(RouteState::Disabled))
        ));
        assert_eq!(begun.elapsed(), LIBRARY_NAMES_WAIT);
    }

    /// Walks of one answer share its wait, and one that finds nothing left asks nothing.
    #[tokio::test(start_paused = true)]
    async fn the_walks_of_one_answer_wait_for_engine_targets_once() {
        let configuration = rift_protocol::configuration::GlobalConfiguration::default();
        let config = rift_cloud_client::Config::try_from(&configuration).expect("config");
        let client = rift_cloud_client::GlobalClient::new(config).expect("client");
        assert!(
            matches!(IndexWait::of_running_answer(), IndexWait::Whole),
            "no answer about the project runs"
        );
        let begun = tokio::time::Instant::now();
        let walk_end = begun + Duration::from_secs(10);
        let asked = std::cell::Cell::new(0);
        let answer = async {
            for _walk in 0..7 {
                let request = async {
                    asked.set(asked.get() + 1);
                    std::future::pending::<Result<(), RiftError>>().await
                };
                let wait = IndexWait::of_running_answer();
                let ended = wait.answer(&client, "getStats", walk_end, request).await;
                assert!(ended.is_none());
            }
        };
        LibraryNames::brief().shared_by(answer).await;
        assert_eq!(asked.get(), 1);
        assert_eq!(begun.elapsed(), LIBRARY_NAMES_WAIT);
    }

    /// A request to a replaced endpoint ends with its client, and an end that still arrives
    /// changes neither the recorded state of the service nor the held answers.
    #[tokio::test]
    async fn an_answer_to_a_replaced_client_changes_nothing() {
        let global = GlobalState::default();
        let configuration = |host: &str| rift_protocol::configuration::GlobalConfiguration {
            endpoint: format!("https://{host}.example.test/rift/rest"),
            ..rift_protocol::configuration::GlobalConfiguration::default()
        };
        let first = configuration("one");
        let (client, generation) = global.client_generation(&first).await.expect("client");
        let asked_release = (Revision::parse(RELEASE).expect("release"), None);
        let key = standard_key(&asked_release, &address(READ_TO_STRING));
        let mut open = global
            .with_running_asks(|asks| asks.start(generation, [key.clone()], std::future::pending()))
            .expect("started");

        let second = configuration("two");
        let (_, current) = global.client_generation(&second).await.expect("client");
        let ended = open.wait_for(Option::is_some);
        let ended = tokio::time::timeout(Duration::from_secs(10), ended).await;
        assert!(
            matches!(ended, Ok(Err(_))),
            "the request ends with its client"
        );

        let batch = StandardBatch::of(&asked_release, &[address(READ_TO_STRING)]).expect("batch");
        let asker = StandardAsker {
            client,
            generation,
            failure_ttl: Duration::from_mins(1),
        };
        let accepted = StandardAnswer {
            evidence: rift_protocol::context::PublicationEvidence::new("analyzer", "corpus")
                .expect("evidence"),
            accepted: accepted_targets(
                answer(RELEASE, &[(READ_TO_STRING, 1)]),
                &batch.asked,
                &asked_release,
            ),
        };
        let refused = rift_error::errors::server::read_unavailable()
            .operation("symbols")
            .detail("the endpoint is gone")
            .error();
        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("the default filter parses");
        asker.settle(&global, &batch, Ok(accepted));
        asker.settle(&global, &batch, Err(refused));
        drop(recorder);
        let states = drain
            .queued_records()
            .into_iter()
            .filter(|record| record.operation() == "global.state")
            .count();
        assert_eq!(states, 0, "the state of the current service is unknown");
        let now = tokio::time::Instant::now();
        assert_eq!(
            global.with_standard_answers(|answers| answers.known(current, &key, now)),
            Known::Unknown
        );
    }

    #[test]
    fn a_warning_counts_the_library_targets_of_its_own_cause() {
        let timed_out = RouteState::Unavailable {
            kind: FailureKind::Api,
            class: rift_protocol::read::GlobalFailureClass::Timeout,
        };
        let library = |name: &str| address(&format!("rift://symbol/rust/std/fs#{name}"));
        let package = |name: &str| address(&format!("rift://symbol/rust/serde#{name}"));
        let unnamed = UnnamedTargets::from([
            (library("copy"), Unnamed::Failed(timed_out)),
            (library("read"), Unnamed::Pending),
            (library("write"), Unnamed::Pending),
            (library("rename"), Unnamed::Undeclared),
            (package("from_str"), Unnamed::Pending),
            (package("to_string"), Unnamed::Failed(timed_out)),
        ]);
        let owners = ["copy", "read", "write", "rename"]
            .map(|name| (library(name), runtime()))
            .into();
        assert_eq!(
            library_warnings(&unnamed, &owners),
            [
                EdgeWarning::GlobalApiUnavailable {
                    targets: 1,
                    failure_class: rift_protocol::read::GlobalFailureClass::Timeout,
                },
                EdgeWarning::GlobalAnswerPending { targets: 3 },
            ]
        );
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
