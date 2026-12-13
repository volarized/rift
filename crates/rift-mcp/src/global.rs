//! Global package routing for current-tree reads.

pub(crate) mod candidates;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};

use rift_cloud_client::{
    Config, ContextRequest, DECLARATION_POSITIONS_MAX, GlobalClient, PACKAGES_MAX,
    PackageAvailability as WireAvailability, PackageContextEntry as WireContextEntry,
    PackageDeclarationRequestPositionEncoding, PackageIdentity as WirePackageIdentity,
    PackagePatternMatch, PackagePatternRequest, PackagePatternRequestInclude,
    PackageSearchCandidate, PackageSearchRequest, PackageSearchRequestInclude,
    PackageSearchRequestPhase, PackageSearchRequestTarget, PreparedContextRequest, QueryTerm,
    Warning, WarningCode,
};
use rift_dependency::DependencyContext;
use rift_error::{RiftError, errors};
use rift_protocol::configuration::GlobalConfiguration;
use rift_protocol::dependencies::{
    PackageAvailability, PackageContextEntry, REQUESTED_PACKAGES_MAX, RequestedPackage,
};
use rift_protocol::identity::{Registry, ReleaseOrigin};
use rift_protocol::read::{
    DEPENDENCY_WARNINGS_MAX, ExactKind, GlobalFailureClass, GlobalPageWarningCode, PackageIdentity,
    Pagination, ReadWarning, ResultOrder, SearchHit, SearchHitTarget, SearchParams,
    SearchParamsTarget, SearchResult, SearchScope, SourceUnitSpan, SymbolFqdn,
};
use rift_ranking::{
    DocumentIdentity, FieldSet, ParsedQuery, QueryPhase, RankedIdentity, RankingInput,
    RankingInputKind, RankingWeights, SearchableField, fuse,
};
use rift_server::{
    CalleeDeclaration, CalleePackage, PackageCallee, PatternDeclaration, PositionEncoding,
    ReadService,
};
use tokio::sync::Mutex;

/// One client shared by reads under the same accepted configuration and credential value.
pub(crate) struct GlobalState {
    telemetry: rift_cloud_client::telemetry::Policy,
    client: Mutex<Option<ClientSlot>>,
    prepared_resolution: Mutex<Option<CachedResolutionRequest>>,
    prepared_resolution_entries: Arc<AtomicU64>,
    _prepared_resolution_reading: Option<Arc<rift_tracing::ObservationGuard>>,
    observation: Arc<StdMutex<Option<ServiceState>>>,
}

impl Default for GlobalState {
    fn default() -> Self {
        let prepared_resolution_entries = Arc::new(AtomicU64::new(0));
        let observed_entries = Arc::downgrade(&prepared_resolution_entries);
        let prepared_resolution_reading = crate::metrics::PREPARED_RESOLUTION_CACHE_ENTRIES
            .observe(move |observation| {
                if let Some(entries) = observed_entries.upgrade() {
                    observation.observe(["prepared_resolution"], entries.load(Ordering::Relaxed));
                }
            })
            .map(Arc::new);
        Self {
            telemetry: rift_cloud_client::telemetry::Policy::of_process(std::path::Path::new(".")),
            client: Mutex::default(),
            prepared_resolution: Mutex::default(),
            prepared_resolution_entries,
            _prepared_resolution_reading: prepared_resolution_reading,
            observation: Arc::default(),
        }
    }
}

impl fmt::Debug for GlobalState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GlobalState")
            .finish_non_exhaustive()
    }
}

struct ClientSlot {
    config: Config,
    credential: Option<OsString>,
    client: GlobalClient,
}

struct CachedResolutionRequest {
    snapshot: Weak<DependencyContext>,
    requested: Vec<RequestedPackage>,
    entries_max: usize,
    context: Arc<DependencyContext>,
    prepared: Arc<PreparedContextRequest>,
}

/// The dependency context one current-tree read sends, beside the snapshot context and the
/// request's `packages` it was derived from, so the route can derive it again under a
/// smaller entry bound the global API advertises.
#[derive(Debug)]
pub(crate) struct ReadContext<'a> {
    /// The context under the compiled entry bound, as `ReadService::read_context` answered it.
    context: Arc<DependencyContext>,
    /// The snapshot's own context.
    snapshot: &'a Arc<DependencyContext>,
    /// The request's `packages`.
    requested: Cow<'a, [RequestedPackage]>,
}

impl<'a> ReadContext<'a> {
    /// The context a read of `reads` sends for `requested` under `scope` and `revision`.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] naming `packages` where `ReadService::read_context` refuses
    /// the argument.
    pub(crate) fn accepted(
        reads: &'a ReadService,
        scope: &SearchScope,
        revision: Option<&rift_protocol::revision::Revision>,
        requested: &'a [RequestedPackage],
        registries: &rift_protocol::configuration::RegistryConfiguration,
    ) -> Result<Self, RiftError> {
        let mut requested = Cow::Borrowed(requested);
        if requested.len() <= REQUESTED_PACKAGES_MAX
            && requested.iter().any(|package| package.registry.is_none())
        {
            for package in requested.to_mut() {
                if package.registry.is_none() {
                    package.registry = Some(
                        registries
                            .for_manager(&package.manager)
                            .ok_or_else(|| {
                                errors::server::read_invalid()
                                    .field("packages")
                                    .violation("package manager has no default registry")
                                    .error()
                            })?
                            .to_string(),
                    );
                }
            }
        }
        Ok(Self {
            context: reads.read_context(scope, revision, &requested)?,
            snapshot: reads.dependency_context(),
            requested,
        })
    }

    /// The context a read of `reads` requesting no package sends: the snapshot's own.
    pub(crate) fn snapshot(reads: &'a ReadService) -> Self {
        Self {
            context: Arc::clone(reads.dependency_context()),
            snapshot: reads.dependency_context(),
            requested: Cow::Borrowed(&[]),
        }
    }

    /// The context this read sends under `entries_max`: its own when it fits, otherwise the
    /// snapshot's with the requested packages applied under that bound.
    fn within(&self, entries_max: usize) -> Arc<DependencyContext> {
        if self.context.entries().len() <= entries_max {
            Arc::clone(&self.context)
        } else {
            Arc::new(self.snapshot.with_requested(&self.requested, entries_max))
        }
    }
}

/// What the global API resolved for one read: the packages it serves, the context
/// entries it holds no release for, the entries a release other than the requested one
/// answers, the service state the read met, and the feature its capabilities did not
/// advertise for the read.
///
/// A read whose route answers no client carries project hits alone, with the typed
/// global warning naming why.
pub(crate) struct GlobalRoute {
    pub(crate) client: Option<GlobalClient>,
    pub(crate) remote_packages: Vec<WirePackageIdentity>,
    context: Arc<DependencyContext>,
    pub(crate) missing_exact: Vec<PackageIdentity>,
    pub(crate) missing_requirements: Vec<PackageContextEntry>,
    substituted: Vec<SubstitutedEntry>,
    pub(crate) state: RouteState,
    unadvertised_feature: Option<String>,
    observation: Arc<StdMutex<Option<ServiceState>>>,
}

/// One context entry the global index answers from a collected release other than the one
/// the entry names: an exact version it holds no release of, or a requirement no collected
/// release satisfies.
#[derive(Clone, Debug, PartialEq)]
struct SubstitutedEntry {
    entry: PackageContextEntry,
    package: PackageIdentity,
}

/// The global service state one read met.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RouteState {
    Disabled,
    Available,
    Unavailable {
        kind: FailureKind,
        class: GlobalFailureClass,
    },
}

/// Protocol warning family for one bounded client failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FailureKind {
    Api,
    Publication,
    Response,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ServiceState {
    NotConfigured,
    Unavailable,
    Available,
}

impl GlobalState {
    pub(crate) fn for_root(root: &std::path::Path) -> Self {
        Self {
            telemetry: rift_cloud_client::telemetry::Policy::of_process(root),
            ..Self::default()
        }
    }

    /// Resolves the read's canonical entries through the global API, within the entry
    /// bound its capabilities advertise.
    pub(crate) async fn route(
        &self,
        configuration: &GlobalConfiguration,
        read: &ReadContext<'_>,
    ) -> GlobalRoute {
        let route = self.route_inner(configuration, read).await;
        route.record_observation();
        route
    }

    /// The route of a read whose enclosing MCP request deadline expired before the
    /// global API answered.
    pub(crate) fn deadline_exceeded(
        &self,
        read: &ReadContext<'_>,
        source: tokio::time::error::Elapsed,
    ) -> GlobalRoute {
        let route = GlobalRoute::unanswered(
            &read.context,
            failure_state(
                &errors::client::request_failed()
                    .operation("global route")
                    .reason("global request deadline elapsed")
                    .source(source)
                    .error(),
            ),
            Arc::clone(&self.observation),
        );
        route.record_observation();
        route
    }

    /// Routes exact callee source owners through the configured global client.
    /// Runtime owners need no package resolution. Installed package owners retain
    /// exact resolution; unversioned standard libraries establish no source owner.
    pub(crate) async fn callee_route(
        &self,
        configuration: &GlobalConfiguration,
        read: &ReadContext<'_>,
        callees: &[PackageCallee],
    ) -> GlobalRoute {
        let route = self.callee_route_inner(configuration, read, callees).await;
        route.record_observation();
        route
    }

    async fn callee_route_inner(
        &self,
        configuration: &GlobalConfiguration,
        read: &ReadContext<'_>,
        callees: &[PackageCallee],
    ) -> GlobalRoute {
        let context = &read.context;
        let unanswered =
            |state| GlobalRoute::unanswered(context, state, Arc::clone(&self.observation));
        if !configuration.enabled {
            return unanswered(RouteState::Disabled);
        }
        if !callees.iter().any(|callee| callee_origin(callee).is_some()) {
            return unanswered(RouteState::Available);
        }
        let client = match self.client(configuration).await {
            Ok(client) => client,
            Err(error) => return unanswered(failure_state(&error)),
        };
        let mut entries = Vec::new();
        for callee in callees {
            let CalleePackage::Installed(package) = callee.package() else {
                continue;
            };
            let entry = rift_cloud_client::PackageContextEntry {
                availability: rift_cloud_client::PackageAvailability::Canonical,
                manager: package.manager.clone(),
                registry: Some(package.registry.clone()),
                name: package.name.clone(),
                version: Some(package.version.clone()),
                requirement: None,
            };
            if !entries.contains(&entry) {
                entries.push(entry);
            }
        }
        if entries.is_empty() {
            if let Err(error) = client.capabilities().await {
                return unanswered(failure_state(&error));
            }
            let mut route = unanswered(RouteState::Available);
            route.client = Some(client);
            return route;
        }
        match client
            .resolve_package_context(&rift_cloud_client::ContextRequest { entries })
            .await
        {
            Ok(resolution) => {
                resolved_route(context, client, resolution, Arc::clone(&self.observation))
            }
            Err(error) => unanswered(failure_state(&error)),
        }
    }

    /// The route of one read: one `/v1/context` request resolves the dependency context, cut
    /// at the entry bound the service advertises. A client that has not learned that bound
    /// yet learns it first from a context naming no entry.
    async fn route_inner(
        &self,
        configuration: &GlobalConfiguration,
        read: &ReadContext<'_>,
    ) -> GlobalRoute {
        let context = &read.context;
        if !configuration.enabled {
            return GlobalRoute::unanswered(
                context,
                RouteState::Disabled,
                Arc::clone(&self.observation),
            );
        }
        if context.entries().is_empty() {
            return GlobalRoute::unanswered(
                context,
                RouteState::Available,
                Arc::clone(&self.observation),
            );
        }
        let client = match self.client(configuration).await {
            Ok(client) => client,
            Err(error) => {
                return GlobalRoute::unanswered(
                    context,
                    failure_state(&error),
                    Arc::clone(&self.observation),
                );
            }
        };
        if !context.entries().iter().any(registry_resolution_entry) {
            return GlobalRoute::unanswered(
                context,
                RouteState::Available,
                Arc::clone(&self.observation),
            );
        }
        let entries_max = match client.dependency_entries_max().await {
            Ok(entries_max) => entries_max,
            Err(error) => {
                return GlobalRoute::unanswered(
                    context,
                    failure_state(&error),
                    Arc::clone(&self.observation),
                );
            }
        };
        let (bounded, prepared) = match self.prepared_resolution_request(read, entries_max).await {
            Ok(prepared) => prepared,
            Err(error) => {
                let bounded = read.within(entries_max);
                return GlobalRoute::unanswered(
                    &bounded,
                    failure_state(&error),
                    Arc::clone(&self.observation),
                );
            }
        };
        match client.resolve_prepared_package_context(&prepared).await {
            Ok(resolution) => {
                resolved_route(&bounded, client, resolution, Arc::clone(&self.observation))
            }
            Err(error) => GlobalRoute::unanswered(
                &bounded,
                failure_state(&error),
                Arc::clone(&self.observation),
            ),
        }
    }

    async fn prepared_resolution_request(
        &self,
        read: &ReadContext<'_>,
        entries_max: usize,
    ) -> Result<(Arc<DependencyContext>, Arc<PreparedContextRequest>), RiftError> {
        let mut held = self.prepared_resolution.lock().await;
        if let Some(cached) = held.as_ref()
            && cached
                .snapshot
                .upgrade()
                .is_some_and(|snapshot| Arc::ptr_eq(&snapshot, read.snapshot))
            && cached.entries_max == entries_max
            && cached.requested == read.requested.as_ref()
        {
            return Ok((Arc::clone(&cached.context), Arc::clone(&cached.prepared)));
        }
        let context = read.within(entries_max);
        let prepared = Arc::new(PreparedContextRequest::new(resolution_request(&context))?);
        *held = Some(CachedResolutionRequest {
            snapshot: Arc::downgrade(read.snapshot),
            requested: read.requested.to_vec(),
            entries_max,
            context: Arc::clone(&context),
            prepared: Arc::clone(&prepared),
        });
        self.prepared_resolution_entries.store(1, Ordering::Relaxed);
        Ok((context, prepared))
    }

    pub(crate) async fn exact_symbol(
        &self,
        configuration: &GlobalConfiguration,
        params: &rift_protocol::symbol_read::ExactSymbolParams,
    ) -> Result<
        rift_protocol::context::PublicationRead<rift_protocol::symbol_read::ExactSymbolResult>,
        RiftError,
    > {
        self.client(configuration)
            .await?
            .symbol_with_evidence(params)
            .await
    }

    pub(crate) async fn client(
        &self,
        configuration: &GlobalConfiguration,
    ) -> Result<GlobalClient, RiftError> {
        let mut config = Config::try_from(configuration)?;
        config.telemetry = self.telemetry.clone();
        let credential = std::env::var_os(&config.token_env);
        let mut held = self.client.lock().await;
        if let Some(slot) = held.as_ref()
            && slot.config == config
            && slot.credential == credential
        {
            return Ok(slot.client.clone());
        }
        let client = GlobalClient::new(config.clone())?;
        *held = Some(ClientSlot {
            config,
            credential,
            client: client.clone(),
        });
        Ok(client)
    }
}

/// Asks the global API which declaration holds each callee's position, one request per
/// position encoding the walk's engines counted in.
///
/// A callee in an installed package is asked at the exact version its install folder
/// names, since a position belongs to one version of a file. A runtime callee is asked
/// only when its source root establishes an exact runtime version. Unversioned standard
/// library positions remain unasked. Each position is answered at the release it names.
/// Past [`DECLARATION_POSITIONS_MAX`] distinct positions in one encoding the rest are left
/// unasked too.
///
/// # Errors
///
/// Returns [`RiftError`] when a request fails; nothing the earlier requests named is
/// kept.
pub(crate) async fn callee_declarations(
    client: &GlobalClient,
    callees: &[PackageCallee],
    _served: &[WirePackageIdentity],
) -> Result<CalleeDeclarations, RiftError> {
    let mut requests = u64::try_from(
        declaration_requests(callees)
            .len()
            .saturating_add(callees.len()),
    )
    .unwrap_or(u64::MAX);
    callee_declarations_bounded(client, callees, &mut requests).await
}

/// Names every position the accepted HTTP request budget can verify; other positions stay unnamed.
pub(crate) async fn callee_declarations_bounded(
    client: &GlobalClient,
    callees: &[PackageCallee],
    requests: &mut u64,
) -> Result<CalleeDeclarations, RiftError> {
    use rift_protocol::source_read::DeclarationPositionResult;
    let mut named = HashMap::new();
    let mut verified = HashMap::new();
    let mut publication = rift_protocol::context::PublicationAgreement::default();
    for request in declaration_requests(callees) {
        if !claim_declaration_request(requests) {
            break;
        }
        let answer = client.find_declarations_with_evidence(&request).await?;
        publication
            .observe(&answer.evidence)
            .map_err(publication_failure)?;
        let encoding = match request.position_encoding {
            rift_protocol::source_read::PositionEncoding::Utf8 => {
                PackageDeclarationRequestPositionEncoding::Utf8
            }
            rift_protocol::source_read::PositionEncoding::Utf16 => {
                PackageDeclarationRequestPositionEncoding::Utf16
            }
        };
        for result in answer.value.results {
            let DeclarationPositionResult::Found {
                position,
                fqdn: id,
                kind,
                target_source,
                target_binding,
            } = result
            else {
                continue;
            };
            if target_binding
                .as_ref()
                .is_some_and(|binding| !binding.is_empty())
            {
                rift_tracing::warn!(
                    component = "global",
                    operation = "declaration_position",
                    "declaration target requires a candidate binding"
                );
                return errors::server::read_unavailable()
                    .operation("declaration position")
                    .detail("no_results_found: target binding cannot be selected")
                    .fail();
            }
            let (Some(selected), Some(target)) = (
                released_source_lookup(&position.unit),
                released_source_lookup(&target_source),
            ) else {
                continue;
            };
            let id = SymbolFqdn::new(target.owner.clone(), &id.language(), &id.path())?;
            if !captured_callee_source(
                client,
                callees,
                &position,
                &id,
                &mut verified,
                requests,
                &mut publication,
            )
            .await?
            {
                continue;
            }
            let key = CalleePosition {
                unit: selected.span.unit.as_str().to_owned(),
                revision: selected.revision.to_string(),
                origin: selected.origin,
                line: position.line,
                character: position.character,
            };
            named.insert(
                (encoding.clone(), key),
                NamedCallee {
                    id,
                    kind,
                    revision: target.revision,
                    origin: target.origin,
                    target_source: Some(target.span),
                },
            );
        }
    }
    Ok(CalleeDeclarations { named, publication })
}

/// Internal owner and state selected by a collected package or runtime source.
struct ReleasedSourceLookup {
    owner: rift_protocol::identity::SymbolNamespace,
    revision: rift_protocol::revision::Revision,
    origin: Option<ReleaseOrigin>,
    span: rift_protocol::read::SourceUnitSpan,
}

fn released_source_lookup(
    uri: &rift_protocol::identity::SourceAddress,
) -> Option<ReleasedSourceLookup> {
    use rift_protocol::identity::{SourceNamespace, SourceTarget, SymbolNamespace};
    let SourceTarget::Path(path) = uri.target() else {
        return None;
    };
    let owner = match uri.namespace() {
        SourceNamespace::Cargo
        | SourceNamespace::Pypi
        | SourceNamespace::Npm
        | SourceNamespace::Maven => SymbolNamespace::registry_package(
            uri.namespace().as_str(),
            uri.selector("registry")?,
            uri.selector("package")?,
        )
        .ok()?,
        SourceNamespace::Stdlib => SymbolNamespace::Runtime {
            runtime: uri.selector("runtime")?.to_owned(),
        },
        _ => return None,
    };
    let revision =
        rift_protocol::revision::Revision::release(&owner, uri.selector("revision")?).ok()?;
    let origin = uri
        .selector("registry")
        .and_then(|registry| Registry::parse(registry).ok())
        .map(ReleaseOrigin::from);
    let unit = rift_protocol::identity::released_source_identity(&owner, path).ok()?;
    Some(ReleasedSourceLookup {
        owner,
        revision,
        origin,
        span: rift_protocol::read::SourceUnitSpan {
            unit: rift_protocol::read::SourceUnitId::parse(&unit).ok()?,
            range: uri
                .range()
                .cloned()
                .unwrap_or(rift_protocol::read::TextRange { start: 0, end: 0 }),
        },
    })
}

/// Whether the declaration the global API named for a runtime callee carries the same bytes
/// as the embedded stub the callee was found in. Callees without embedded stub bytes pass.
async fn captured_callee_source(
    client: &GlobalClient,
    callees: &[PackageCallee],
    position: &rift_protocol::source_read::SourcePosition,
    id: &SymbolFqdn,
    verified: &mut HashMap<String, bool>,
    requests: &mut u64,
    publication: &mut rift_protocol::context::PublicationAgreement,
) -> Result<bool, RiftError> {
    let Some(selected) = released_source_lookup(&position.unit) else {
        return Ok(false);
    };
    for callee in callees {
        let Some(held) = callee.captured_source() else {
            continue;
        };
        let Some((origin, release)) = callee_release(callee) else {
            continue;
        };
        let Ok(unit) = rift_core::SourceUnitId::for_origin(&origin, callee.path()) else {
            continue;
        };
        let unit = rift_protocol::read::SourceUnitId(unit.to_string());
        if unit != selected.span.unit {
            continue;
        }
        let parsed = rift_protocol::identity::SymbolFqdn::parse(id.as_str());
        let CalleePackage::Runtime(runtime) = callee.package() else {
            return Ok(false);
        };
        if selected.revision != release
            || parsed.ok().is_none_or(|identity| {
                runtime
                    .namespace()
                    .map_or(true, |owner| !identity.matches_namespace(&owner))
            })
        {
            return Ok(false);
        }
        let verified_key = format!("{} {release}", id.as_str());
        if let Some(matched) = verified.get(&verified_key) {
            return Ok(*matched);
        }
        let uri = position.unit.with_range(rift_protocol::read::TextRange {
            start: 0,
            end: held.len() as u64,
        })?;
        let mut request = rift_protocol::source_bytes::ReadSourceParams::bytes(uri);
        request
            .include
            .insert(rift_protocol::source_bytes::SourceInclude::Syntax);
        if !claim_declaration_request(requests) {
            return Ok(false);
        }
        let answer = client.read_source_with_evidence(&request).await?;
        publication
            .observe(&answer.evidence)
            .map_err(publication_failure)?;
        let matched = match answer.value {
            rift_protocol::source_bytes::ReadSourceResult::Read(read) => {
                captured_source_matches(&read, &request.uri, held)
            }
            rift_protocol::source_bytes::ReadSourceResult::Unavailable(_) => false,
        };
        verified.insert(verified_key, matched);
        return Ok(matched);
    }
    Ok(true)
}

fn claim_declaration_request(requests: &mut u64) -> bool {
    let Some(remaining) = requests.checked_sub(1) else {
        return false;
    };
    *requests = remaining;
    true
}

/// Verifies exact runtime bytes and declaration metadata at the selected source address.
fn captured_source_matches(
    read: &rift_protocol::source_bytes::SourceRead,
    uri: &rift_protocol::identity::SourceAddress,
    held: &str,
) -> bool {
    let [
        rift_protocol::source_bytes::SourceContent::Text {
            uri: returned,
            text,
            ..
        },
    ] = read.contents.as_slice()
    else {
        return false;
    };
    if returned != uri || text != held {
        return false;
    }
    let Some(syntax) = &read.syntax else {
        return false;
    };
    let file = uri.without_range();
    syntax.iter().any(|element| {
        element
            .kinds
            .contains(&rift_protocol::read::SyntaxKind::Declaration)
    }) && syntax.iter().all(|element| {
        element.unit == file
            && element.range.start <= element.range.end
            && element.range.end <= held.len() as u64
    })
}

/// The requests asking for `callees`' positions: one per position encoding, each within
/// the positions bound, every position once.
fn declaration_requests(
    callees: &[PackageCallee],
) -> Vec<rift_protocol::source_read::FindDeclarationsParams> {
    batched_positions(callees.iter().filter_map(|callee| {
        let origin = callee_origin(callee)?;
        Some((wire_encoding(callee), callee_position(callee, &origin)?))
    }))
}

/// How the engine that named `callee` counts characters, as a request spells it.
const fn wire_encoding(callee: &PackageCallee) -> PackageDeclarationRequestPositionEncoding {
    match callee.encoding() {
        PositionEncoding::Utf8 => PackageDeclarationRequestPositionEncoding::Utf8,
        PositionEncoding::Utf16 => PackageDeclarationRequestPositionEncoding::Utf16,
    }
}

// A request holds at most `DECLARATION_POSITIONS_MAX` positions, each in one package, so
// it never names more packages than the client's own packages bound.
const _: () = assert!(DECLARATION_POSITIONS_MAX <= PACKAGES_MAX);

/// `positions` batched into one request per encoding, each position once, in the order
/// met. A request stops taking positions at [`DECLARATION_POSITIONS_MAX`]; the positions
/// past it stay unasked.
fn batched_positions(
    positions: impl IntoIterator<Item = (PackageDeclarationRequestPositionEncoding, CalleePosition)>,
) -> Vec<rift_protocol::source_read::FindDeclarationsParams> {
    use rift_protocol::source_read::{
        FindDeclarationsParams, PositionEncoding as Encoding, SourcePosition,
    };
    let mut requests: Vec<FindDeclarationsParams> = Vec::new();
    let mut asked = HashSet::new();
    for (position_encoding, key) in positions {
        let (Ok(unit), Ok(revision)) = (
            rift_protocol::read::SourceUnitId::parse(&key.unit),
            rift_protocol::revision::Revision::parse(&key.revision),
        ) else {
            continue;
        };
        let encoding = match position_encoding {
            PackageDeclarationRequestPositionEncoding::Utf8 => Encoding::Utf8,
            PackageDeclarationRequestPositionEncoding::Utf16 => Encoding::Utf16,
        };
        let held = requests
            .iter()
            .position(|request| request.position_encoding == encoding);
        let index = held.unwrap_or_else(|| {
            requests.push(FindDeclarationsParams {
                position_encoding: encoding,
                positions: Vec::new(),
            });
            requests.len() - 1
        });
        let request = &mut requests[index];
        if request.positions.len() >= DECLARATION_POSITIONS_MAX
            || !asked.insert((position_encoding, key.clone()))
        {
            continue;
        }
        let span = rift_protocol::read::SourceUnitSpan {
            unit,
            range: rift_protocol::read::TextRange { start: 0, end: 0 },
        };
        let Ok(uri) = rift_protocol::source_bytes::selected_source_address(
            &span,
            &revision,
            key.origin.as_ref(),
        ) else {
            continue;
        };
        request.positions.push(SourcePosition {
            unit: uri.without_range(),
            line: key.line,
            character: key.character,
        });
    }
    requests
}

/// The exact physical source origin established by the callee's installed root.
/// Unversioned standard libraries establish no released source identity.
fn callee_origin(callee: &PackageCallee) -> Option<rift_protocol::read::SourceLocation> {
    callee_release(callee).map(|(origin, _)| origin)
}

/// The callee's physical source origin and the release whose bytes hold it; `None` for an
/// unversioned standard library or a version its ecosystem does not spell canonically.
fn callee_release(
    callee: &PackageCallee,
) -> Option<(
    rift_protocol::read::SourceLocation,
    rift_protocol::revision::Revision,
)> {
    match callee.package() {
        CalleePackage::Installed(package) => Some((
            rift_protocol::read::SourceLocation::Dependency {
                package: package.clone(),
            },
            package.release().ok()?,
        )),
        CalleePackage::Runtime(runtime) => Some((
            rift_protocol::read::SourceLocation::Stdlib {
                runtime: Some(runtime.clone()),
            },
            runtime.release().ok()?,
        )),
        CalleePackage::StandardLibrary(_) => None,
    }
}

/// The key of `callee`'s position in its source origin; `None` for a line or character past the
/// bound a request carries.
fn callee_position(
    callee: &PackageCallee,
    origin: &rift_protocol::read::SourceLocation,
) -> Option<CalleePosition> {
    let position = callee.position();
    let line = u64::from(position.line);
    let character = u64::from(position.character);
    let within_bound = line <= rift_protocol::source_read::SOURCE_POSITION_MAX
        && character <= rift_protocol::source_read::SOURCE_POSITION_MAX;
    if !within_bound {
        return None;
    }
    let (_, revision) = callee_release(callee)?;
    let unit = rift_core::SourceUnitId::for_origin(origin, callee.path()).ok()?;
    let release_origin = match origin {
        rift_protocol::read::SourceLocation::Dependency { package } => Some(ReleaseOrigin::from(
            Registry::parse(&package.registry).ok()?,
        )),
        _ => None,
    };
    Some(CalleePosition {
        unit: unit.to_string(),
        revision: revision.to_string(),
        origin: release_origin,
        line,
        character,
    })
}

/// Package candidate phases retained under their original captured view.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CapturedGlobalSearchCandidates {
    pub(crate) view: Option<rift_protocol::symbol_read::CapturedView>,
    pub(crate) publication: Option<rift_protocol::context::PublicationEvidence>,
    pub(crate) candidates: GlobalSearchCandidates,
}

/// Reads both package candidate phases under one captured selection.
pub(crate) async fn captured_package_search(
    client: &GlobalClient,
    params: &SearchParams,
    query: &ParsedQuery,
    packages: &[WirePackageIdentity],
) -> Result<CapturedGlobalSearchCandidates, RiftError> {
    if params.target == rift_protocol::read::SearchParamsTarget::File {
        return Ok(CapturedGlobalSearchCandidates::default());
    }
    let page_limit = rift_cloud_client::PAGE_LIMIT_MAX;
    let precise_page = client
        .search_packages_pages(
            &search_request(params, query, packages, QueryPhase::Precise),
            page_limit,
        )
        .await?;
    let view = precise_page.view.clone();
    let publication = rift_protocol::context::PublicationEvidence::new(
        &precise_page.analyzer_revision,
        &precise_page.corpus_revision,
    )
    .map_err(publication_failure)?;
    let mut warnings = page_warnings(precise_page.warnings);
    let precise = precise_page
        .items
        .into_iter()
        .map(PackageSearchCandidate::try_from)
        .collect::<Result<Vec<_>, _>>()?;
    let broad = if query.has_broad_phase() && precise.len() < rift_cloud_client::CANDIDATE_POOL_MAX
    {
        let mut request = search_request(params, query, packages, QueryPhase::Broad);
        request.view = Some(view.id.as_str().to_owned());
        let broad_page = client.search_packages_pages(&request, page_limit).await?;
        let broad_publication = rift_protocol::context::PublicationEvidence::new(
            &broad_page.analyzer_revision,
            &broad_page.corpus_revision,
        )
        .map_err(publication_failure)?;
        publication
            .accept(&broad_publication)
            .map_err(publication_failure)?;
        if broad_page.view != view {
            return Err(publication_failure(
                rift_protocol::context::SelectionUnavailable::Stale,
            ));
        }
        extend_page_warnings(&mut warnings, broad_page.warnings);
        broad_page
            .items
            .into_iter()
            .map(PackageSearchCandidate::try_from)
            .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };
    Ok(CapturedGlobalSearchCandidates {
        view: Some(view),
        publication: Some(publication),
        candidates: GlobalSearchCandidates {
            precise,
            broad,
            warnings,
        },
    })
}

pub(crate) fn publication_failure(
    reason: rift_protocol::context::SelectionUnavailable,
) -> RiftError {
    errors::server::read_unavailable()
        .operation("publication agreement")
        .detail(format!(
            "selected publication unavailable: {:?}",
            reason.reason()
        ))
        .error()
}

/// Package search candidates grouped by ranking phase.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct GlobalSearchCandidates {
    pub(crate) precise: Vec<PackageSearchCandidate>,
    pub(crate) broad: Vec<PackageSearchCandidate>,
    pub(crate) warnings: Vec<ReadWarning>,
}

/// Reads one bounded page of package matches for an accepted `pattern` search.
/// The request uses the advertised maximum result count.
pub(crate) async fn package_patterns(
    client: &GlobalClient,
    params: &SearchParams,
    packages: &[WirePackageIdentity],
) -> Result<GlobalPatternMatches, RiftError> {
    let Some(pattern) = params.pattern.clone() else {
        return Ok(GlobalPatternMatches::default());
    };
    let request = PackagePatternRequest {
        registry: params.registry.clone(),
        revision: None,
        pattern,
        packages: Some(packages.to_vec()),
        include: includes_source(params)
            .then_some(PackagePatternRequestInclude { source: Some(true) }),
    };
    let page = client
        .search_package_patterns(
            &request,
            rift_cloud_client::PAGE_LIMIT_MAX
                .min(client.capabilities().await?.bounds.page_limit_max),
            1,
        )
        .await?;
    let warnings = page_warnings(page.warnings);
    let matches = page
        .items
        .iter()
        .map(PackagePatternMatch::try_from)
        .collect::<Result<Vec<_>, _>>()?;
    let publication = Some(
        rift_protocol::context::PublicationEvidence::new(
            &page.analyzer_revision,
            &page.corpus_revision,
        )
        .map_err(publication_failure)?,
    );
    Ok(GlobalPatternMatches {
        publication,
        matches,
        warnings,
    })
}

/// Package pattern matches and page warnings returned by one remote read.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct GlobalPatternMatches {
    pub(crate) publication: Option<rift_protocol::context::PublicationEvidence>,
    pub(crate) matches: Vec<PackagePatternMatch>,
    pub(crate) warnings: Vec<ReadWarning>,
}

fn includes_source(params: &SearchParams) -> bool {
    params.include.source
}

fn page_warnings(warnings: Vec<Warning>) -> Vec<ReadWarning> {
    let mut mapped = Vec::new();
    extend_page_warnings(&mut mapped, warnings);
    mapped
}

fn extend_page_warnings(target: &mut Vec<ReadWarning>, warnings: Vec<Warning>) {
    for warning in warnings {
        if target.len() == rift_cloud_client::WARNINGS_MAX {
            break;
        }
        let warning = ReadWarning::GlobalPageWarning {
            warning_code: match warning.code {
                WarningCode::QueryNarrowed => GlobalPageWarningCode::QueryNarrowed,
                WarningCode::SourceTruncated => GlobalPageWarningCode::SourceTruncated,
                WarningCode::PublicationChanged => GlobalPageWarningCode::PublicationChanged,
                WarningCode::FeatureUnavailable => GlobalPageWarningCode::FeatureUnavailable,
                WarningCode::ResultTruncated => GlobalPageWarningCode::ResultTruncated,
                WarningCode::RequirementUnsatisfied | WarningCode::Unknown => {
                    GlobalPageWarningCode::Unknown
                }
            },
            detail: warning.detail,
        };
        if !target.contains(&warning) {
            target.push(warning);
        }
    }
}

fn search_request(
    params: &SearchParams,
    query: &ParsedQuery,
    packages: &[WirePackageIdentity],
    phase: QueryPhase,
) -> PackageSearchRequest {
    PackageSearchRequest {
        registry: params.registry.clone(),
        revision: None,
        query: Some(query.source().to_owned()),
        terms: Some(
            query
                .members()
                .iter()
                .map(|member| QueryTerm {
                    text: member.text().to_owned(),
                    phrase: member.is_phrase(),
                    prefix: phase == QueryPhase::Broad && !member.is_phrase(),
                })
                .collect(),
        ),
        identifiers: Some(
            query
                .candidates()
                .into_iter()
                .map(|candidate| candidate.text().to_owned())
                .collect(),
        ),
        include: (includes_source(params) || params.include.providers).then_some(
            PackageSearchRequestInclude {
                source: includes_source(params).then_some(true),
                providers: params.include.providers.then_some(true),
            },
        ),
        packages: Some(packages.to_vec()),
        phase: Some(match phase {
            QueryPhase::Precise => PackageSearchRequestPhase::Precise,
            QueryPhase::Broad => PackageSearchRequestPhase::Broad,
        }),
        // A commit search is refused past the `local` scope before any global request, so
        // it never reaches this mapping.
        target: match params.target {
            rift_protocol::read::SearchParamsTarget::Symbol
            | rift_protocol::read::SearchParamsTarget::File
            | rift_protocol::read::SearchParamsTarget::Commit => None,
            rift_protocol::read::SearchParamsTarget::Documentation => {
                Some(PackageSearchRequestTarget::Documentation)
            }
            rift_protocol::read::SearchParamsTarget::All => Some(PackageSearchRequestTarget::All),
        },
        traversal: None,
        view: None,
    }
}

/// The shares a merge fuses the project's own order and the global index's candidates
/// under: equal parts for the two.
const MERGE_WEIGHTS: RankingWeights = RankingWeights::fixed(0.5, 0.5, 0.0);

/// The declarations the global API named at one walk's package callee positions.
#[derive(Debug, Default)]
pub(crate) struct CalleeDeclarations {
    /// The declaration answered at each position asked, with its kind, by the position's
    /// encoding and key.
    named: HashMap<(PackageDeclarationRequestPositionEncoding, CalleePosition), NamedCallee>,
    pub(crate) publication: rift_protocol::context::PublicationAgreement,
}

#[derive(Debug)]
struct NamedCallee {
    id: SymbolFqdn,
    kind: ExactKind,
    revision: rift_protocol::revision::Revision,
    origin: Option<ReleaseOrigin>,
    target_source: Option<SourceUnitSpan>,
}

/// One package position as a request carries it and its answer names it.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CalleePosition {
    unit: String,
    revision: String,
    origin: Option<ReleaseOrigin>,
    line: u64,
    character: u64,
}

impl CalleeDeclarations {
    /// The declaration the global API named at `callee`'s position, with its kind and the
    /// exact package holding it; `None` for a position it answered no declaration at, or
    /// one left unasked.
    pub(crate) fn declaration(&self, callee: &PackageCallee) -> Option<CalleeDeclaration> {
        let origin = callee_origin(callee)?;
        let key = (wire_encoding(callee), callee_position(callee, &origin)?);
        let NamedCallee {
            id,
            kind,
            revision,
            origin: target_origin,
            target_source,
        } = self.named.get(&key)?;
        Some(CalleeDeclaration {
            id: id.clone(),
            kind: kind.clone(),
            origin,
            revision: revision.clone(),
            target_origin: target_origin.clone(),
            target_source: target_source.clone(),
        })
    }
}

/// Returns the decoded declaration path used for identifier ranking.
fn symbol_qualified_name(identity: &SymbolFqdn) -> String {
    identity.qualified_path().join("/")
}

/// Merges package candidates into local search hits while retaining traversal-only hits,
/// then pages them at `limit`, the request's accepted page size.
///
/// # Errors
///
/// Returns a registered error naming a project hit that carries no identity, names a
/// source unit that does not parse, or whose identity the ranking refuses. The project
/// read answers none of these, so each is a broken invariant in that read.
pub(crate) fn merge_search(
    params: &SearchParams,
    limit: usize,
    mut local: SearchResult,
    remote: GlobalSearchCandidates,
) -> Result<SearchResult, RiftError> {
    let parsed = params
        .query
        .as_deref()
        .and_then(|query| ParsedQuery::parse(query).ok());
    let mut payloads = std::collections::BTreeMap::new();
    let mut local_order = Vec::new();
    let mut history_order = Vec::new();
    for hit in local.results.drain(..) {
        let identity = ranking_identity(&hit)?;
        // A hit only retained revisions hold ranks after every current hit of both sides.
        let order = if hit.last_revision.is_some() {
            &mut history_order
        } else {
            &mut local_order
        };
        order.push(ranked_search_hit(
            identity.clone(),
            FieldSet::of(SearchableField::Name),
            parsed.as_ref(),
            &hit,
        ));
        payloads.insert(identity, hit);
    }
    let mut precise = Vec::new();
    for candidate in remote.precise {
        payloads
            .entry(candidate.identity.clone())
            .or_insert_with(|| candidate.hit.clone());
        precise.push(ranked_search_hit(
            candidate.identity.clone(),
            candidate_fields(&candidate.hit),
            parsed.as_ref(),
            &candidate.hit,
        ));
    }
    let mut broad = Vec::new();
    for candidate in remote.broad {
        payloads
            .entry(candidate.identity.clone())
            .or_insert_with(|| candidate.hit.clone());
        broad.push(ranked_search_hit(
            candidate.identity.clone(),
            candidate_fields(&candidate.hit),
            parsed.as_ref(),
            &candidate.hit,
        ));
    }
    let local_input = RankingInput::new(RankingInputKind::Identifier, local_order);
    let remote_input = RankingInput::new(RankingInputKind::Lexical, precise);
    let keep_max = payloads.len().max(1);
    let mut ranked = fuse(
        &[local_input, remote_input],
        MERGE_WEIGHTS,
        QueryPhase::Precise,
        keep_max,
    );
    if ranked.len() < keep_max {
        let broad_input = RankingInput::new(RankingInputKind::Lexical, broad);
        let broad_ranked = fuse(&[broad_input], MERGE_WEIGHTS, QueryPhase::Broad, keep_max);
        ranked.append_phase(broad_ranked, keep_max);
    }
    if ranked.len() < keep_max && !history_order.is_empty() {
        let history_input = RankingInput::new(RankingInputKind::Identifier, history_order);
        let history_ranked = fuse(
            &[history_input],
            MERGE_WEIGHTS,
            QueryPhase::Precise,
            keep_max,
        );
        ranked.append_phase(history_ranked, keep_max);
    }
    let include_score = params.include.score;
    let mut ordered = ranked
        .candidates()
        .iter()
        .filter_map(|candidate| {
            payloads.get(candidate.identity()).cloned().map(|mut hit| {
                hit.score = include_score.then(|| candidate.score());
                hit
            })
        })
        .collect::<Vec<_>>();
    order_search_hits(&mut ordered, params.order);
    let (results, pagination) = page_window(ordered, params.page, limit);
    Ok(SearchResult {
        view: None,
        revision: project_revision(params, local.revision),
        results,
        pagination,
        warnings: local.warnings,
    })
}

/// Retains the original identifier comparison beside each project or package search hit.
fn ranked_search_hit(
    identity: DocumentIdentity,
    fields: FieldSet,
    query: Option<&ParsedQuery>,
    hit: &SearchHit,
) -> RankedIdentity {
    let ranked = RankedIdentity::new(identity, fields);
    let (Some(query), SearchHitTarget::Symbol { symbol }) = (query, &hit.hit) else {
        return ranked;
    };
    let Some(symbol_fqdn) = &symbol.fqdn else {
        return ranked;
    };
    let qualified_name = symbol_qualified_name(symbol_fqdn);
    let matched = query
        .candidates()
        .iter()
        .filter_map(|candidate| {
            rift_ranking::identifier_match(candidate.text(), &symbol.name, &qualified_name)
        })
        .min();
    match matched {
        Some(matched) => ranked.with_identifier_match(matched),
        None => ranked,
    }
}

/// Adds the package matches of a `pattern` search after the project's, then pages the
/// answer at `limit`, the request's accepted page size.
///
/// Pattern hits carry no score, so `relevance` keeps the collected order: the project's
/// matches by path, then offset, then the packages' in the order the global API answered
/// them, by package, path, and offset. As in the project, each declaration holding a match
/// answers once, at its first match, keyed by its package (manager, registry, name, and
/// version) and its [`PatternDeclaration`]: a symbol declared in several files answers once
/// per file, and a file two package versions or registries share answers once per package,
/// since its source unit names neither. `target` selects the file hits, the declaration
/// hits, or both.
pub(crate) fn merge_patterns(
    params: &SearchParams,
    limit: usize,
    local: SearchResult,
    remote: GlobalPatternMatches,
) -> SearchResult {
    let mut hits = local.results;
    let mut declared = std::collections::BTreeSet::new();
    let answered = remote
        .matches
        .iter()
        .map(|matched| {
            matched.declaration.as_ref().is_some_and(|declaration| {
                PatternDeclaration::of(declaration)
                    .is_none_or(|key| declared.insert((&matched.package, key)))
            })
        })
        .collect::<Vec<_>>();
    for (matched, answered) in remote.matches.into_iter().zip(answered) {
        if params.target != SearchParamsTarget::File
            && answered
            && let Some(declaration) = matched.declaration
        {
            hits.push(declaration);
        }
        if params.target != SearchParamsTarget::Symbol {
            hits.push(matched.file);
        }
    }
    order_search_hits(&mut hits, params.order);
    let (results, pagination) = page_window(hits, params.page, limit);
    let mut warnings = local.warnings;
    warnings.extend(remote.warnings);
    SearchResult {
        view: None,
        revision: project_revision(params, local.revision),
        results,
        pagination,
        warnings,
    }
}

/// The project revision a merged answer reports: the project read's, unless the `global`
/// scope read packages alone.
fn project_revision(
    params: &SearchParams,
    local: Option<rift_protocol::revision::Revision>,
) -> Option<rift_protocol::revision::Revision> {
    local.filter(|_| params.scope != SearchScope::Global)
}

fn candidate_fields(hit: &SearchHit) -> FieldSet {
    let fields: FieldSet = hit
        .matched_by
        .iter()
        .filter_map(|field| match field {
            rift_protocol::read::MatchedField::Name => Some(SearchableField::Name),
            rift_protocol::read::MatchedField::Signature => Some(SearchableField::Signature),
            rift_protocol::read::MatchedField::Documentation => {
                Some(SearchableField::Documentation)
            }
            rift_protocol::read::MatchedField::Content => Some(SearchableField::FileContent),
            _ => None,
        })
        .collect();
    if fields.is_empty() {
        FieldSet::of(SearchableField::QualifiedName)
    } else {
        fields
    }
}

/// The identity a project search hit ranks under: its symbol address, or the source unit
/// and qualified name for a hit that names a unit, its path for a file, its address for a
/// syntax element, its block for documentation, and its revision for a commit.
fn ranking_identity(hit: &SearchHit) -> Result<DocumentIdentity, RiftError> {
    let identity = match (&hit.hit, hit.unit.as_ref(), hit.path.as_ref()) {
        (SearchHitTarget::Symbol { symbol }, unit, _) => {
            let symbol_fqdn = symbol.fqdn.as_ref().ok_or_else(|| {
                let hit = search_hit_key(hit);
                let hit = if hit.is_empty() { "symbol" } else { hit };
                errors::mcp::project_hit_identity_missing().hit(hit).error()
            })?;
            match unit {
                Some(unit) => unit_identity(unit, symbol_fqdn)?,
                None => {
                    DocumentIdentity::new(symbol_fqdn.as_str().to_owned()).map_err(|error| {
                        errors::mcp::project_hit_identity_refused()
                            .hit(symbol_fqdn.as_str().to_owned())
                            .cause(error)
                            .error()
                    })?
                }
            }
        }
        (SearchHitTarget::File { .. }, _, path) => {
            let path = path.ok_or_else(|| {
                errors::mcp::project_hit_identity_missing()
                    .hit("file")
                    .error()
            })?;
            DocumentIdentity::new(path.0.clone()).map_err(|error| {
                errors::mcp::project_hit_identity_refused()
                    .hit(&path.0)
                    .cause(error)
                    .error()
            })?
        }
        (SearchHitTarget::Documentation { documentation }, ..) => {
            DocumentIdentity::for_documentation_block(&documentation.block.identity.0).map_err(
                |error| {
                    errors::mcp::project_hit_identity_refused()
                        .hit(&documentation.block.identity.0)
                        .cause(error)
                        .error()
                },
            )?
        }
        (SearchHitTarget::Commit { commit }, ..) => {
            DocumentIdentity::new(commit.revision.0.clone()).map_err(|error| {
                errors::mcp::project_hit_identity_refused()
                    .hit(&commit.revision.0)
                    .cause(error)
                    .error()
            })?
        }
    };
    Ok(identity)
}

/// A unit-addressed symbol hit's identity: its source unit and the qualified name its
/// symbol address encodes.
fn unit_identity(
    unit: &rift_protocol::read::SourceUnitId,
    symbol_fqdn: &SymbolFqdn,
) -> Result<DocumentIdentity, RiftError> {
    let unit = rift_core::SourceUnitId::parse(&unit.0).map_err(|_| {
        errors::mcp::project_hit_unit_invalid()
            .hit(symbol_fqdn.as_str().to_owned())
            .error()
    })?;
    let qualified_name = symbol_qualified_name(symbol_fqdn);
    DocumentIdentity::for_unit(&unit, &qualified_name).map_err(|error| {
        errors::mcp::project_hit_identity_refused()
            .hit(symbol_fqdn.as_str().to_owned())
            .cause(error)
            .error()
    })
}

pub(crate) fn order_search_hits(hits: &mut [SearchHit], order: ResultOrder) {
    // A hit only retained revisions hold follows every current hit in each order.
    let history = |left: &SearchHit, right: &SearchHit| {
        left.last_revision
            .is_some()
            .cmp(&right.last_revision.is_some())
    };
    match order {
        ResultOrder::Relevance => hits.sort_by(history),
        ResultOrder::Path => hits.sort_by(|left, right| {
            history(left, right)
                .then_with(|| left.path.is_none().cmp(&right.path.is_none()))
                .then_with(|| left.path.cmp(&right.path))
                .then_with(|| left.unit.cmp(&right.unit))
                .then_with(|| search_hit_key(left).cmp(search_hit_key(right)))
        }),
        ResultOrder::Identity => hits.sort_by(|left, right| {
            history(left, right).then_with(|| search_hit_key(left).cmp(search_hit_key(right)))
        }),
    }
}

fn search_hit_key(hit: &SearchHit) -> &str {
    match &hit.hit {
        SearchHitTarget::Symbol { symbol } => symbol
            .fqdn
            .as_ref()
            .map_or(symbol.name.as_str(), |identity| identity.as_str()),
        SearchHitTarget::File { .. } => hit.path.as_ref().map_or("", |path| path.0.as_str()),
        SearchHitTarget::Documentation { documentation } => documentation.block.identity.0.as_str(),
        SearchHitTarget::Commit { commit } => commit.revision.0.as_str(),
    }
}

pub(crate) fn page_window<T>(items: Vec<T>, page: u64, limit: usize) -> (Vec<T>, Pagination) {
    let pagination = Pagination::new(page, limit as u64, items.len() as u64);
    let start = pagination.offset();
    let results = items.into_iter().skip(start).take(limit).collect();
    (results, pagination)
}

impl GlobalRoute {
    /// Discards a remote lane that failed after the resolution: the read answers project
    /// hits alone, with the typed global warning naming the failure.
    ///
    /// A lane the global API does not advertise is no failure of the
    /// service: the resolution's own warnings stand, and the read warns
    /// `feature_unavailable` naming the feature.
    pub(crate) fn discard_remote(&mut self, error: &RiftError) {
        self.client = None;
        self.remote_packages.clear();
        if error.slug().as_str() == "rift.client.configuration_invalid"
            && client_field(error, "field") == Some("feature")
            && let Some(feature) = client_field(error, "violation")
                .and_then(|value| value.strip_prefix("global API does not advertise feature: "))
        {
            self.unadvertised_feature = Some(feature.to_owned());
            return;
        }
        self.missing_exact.clear();
        self.missing_requirements.clear();
        self.substituted.clear();
        self.state = failure_state(error);
        self.record_observation();
    }

    /// The warnings a read whose `scope` reaches packages carries: the typed global
    /// warning when the global API did not answer, or `feature_unavailable` when it
    /// does not advertise the feature the read needs, then at most
    /// `DEPENDENCY_WARNINGS_MAX` package and dependency-context warnings together. Those
    /// name each degraded resolver in resolver order, each context entry no public registry
    /// serves with the missing capability its kind names, each entry the global publication
    /// holds no release for, and each entry a release other than the requested one answers,
    /// in that order.
    pub(crate) fn warnings(&self) -> Vec<ReadWarning> {
        let degraded = self.context.degradations().iter().map(|degradation| {
            ReadWarning::PackageContextDegraded {
                resolver: degradation.resolver.as_str().to_owned(),
                reason: degradation.reason.clone(),
            }
        });
        let unavailable = self.context.unavailable_entries().filter_map(|entry| {
            let reason = entry.availability.unavailable_reason()?;
            Some(ReadWarning::PackageUnavailable {
                entry: entry.clone(),
                reason: reason.to_owned(),
            })
        });
        let absent = self
            .missing_exact
            .iter()
            .cloned()
            .map(|package| ReadWarning::PackageAbsent { package })
            .chain(
                self.missing_requirements
                    .iter()
                    .cloned()
                    .map(|entry| ReadWarning::PackageRequirementAbsent { entry }),
            );
        let substituted =
            self.substituted
                .iter()
                .cloned()
                .map(|substituted| ReadWarning::PackageSubstituted {
                    entry: substituted.entry,
                    package: substituted.package,
                });
        self.state_warning()
            .into_iter()
            .chain(
                self.unadvertised_feature
                    .as_deref()
                    .map(unadvertised_feature_warning),
            )
            .chain(
                degraded
                    .chain(unavailable)
                    .chain(absent)
                    .chain(substituted)
                    .take(DEPENDENCY_WARNINGS_MAX),
            )
            .collect()
    }

    /// The warnings a read that asked the global API for no package facts of its own
    /// carries: the typed warning naming why the global API did not answer, or
    /// `feature_unavailable` naming the feature the global API does not advertise.
    pub(crate) fn service_warnings(&self) -> Vec<ReadWarning> {
        self.state_warning()
            .into_iter()
            .chain(
                self.unadvertised_feature
                    .as_deref()
                    .map(unadvertised_feature_warning),
            )
            .collect()
    }

    /// The typed warning naming why the global API did not answer, absent when it did.
    fn state_warning(&self) -> Option<ReadWarning> {
        match self.state {
            RouteState::Disabled => Some(ReadWarning::GlobalAccessDisabled),
            RouteState::Available => None,
            RouteState::Unavailable { kind, class } => Some(match kind {
                FailureKind::Api => ReadWarning::GlobalApiUnavailable {
                    failure_class: class,
                },
                FailureKind::Publication => ReadWarning::GlobalPublicationIncompatible {
                    failure_class: class,
                },
                FailureKind::Response => ReadWarning::GlobalResponseInvalid {
                    failure_class: class,
                },
            }),
        }
    }

    /// A route no resolution answered: no client, and no package facts.
    fn unanswered(
        context: &Arc<DependencyContext>,
        state: RouteState,
        observation: Arc<StdMutex<Option<ServiceState>>>,
    ) -> Self {
        Self {
            client: None,
            remote_packages: Vec::new(),
            context: Arc::clone(context),
            missing_exact: Vec::new(),
            missing_requirements: Vec::new(),
            substituted: Vec::new(),
            state,
            unadvertised_feature: None,
            observation,
        }
    }

    fn record_observation(&self) {
        let service_state = self.state.service_state();
        let transitioned = {
            let mut observed = match self.observation.lock() {
                Ok(observed) => observed,
                Err(poisoned) => poisoned.into_inner(),
            };
            if *observed == Some(service_state) {
                false
            } else {
                *observed = Some(service_state);
                true
            }
        };
        if transitioned {
            log_service_transition(self.state);
        }
    }
}

/// The warning a read carries when the global API does not advertise
/// `feature`, which the read needs for its package facts.
fn unadvertised_feature_warning(feature: &str) -> ReadWarning {
    ReadWarning::GlobalPageWarning {
        warning_code: GlobalPageWarningCode::FeatureUnavailable,
        detail: Some(format!(
            "the global API does not advertise the `{feature}` feature, so no package \
             answers this read"
        )),
    }
}

impl RouteState {
    fn service_state(self) -> ServiceState {
        match self {
            Self::Disabled => ServiceState::NotConfigured,
            Self::Available => ServiceState::Available,
            Self::Unavailable { .. } => ServiceState::Unavailable,
        }
    }
}

fn log_service_transition(state: RouteState) {
    match state {
        RouteState::Disabled => rift_tracing::info!(
            component = "global",
            operation = "global.state",
            state = "not_configured",
            "global service state changed"
        ),
        RouteState::Available => rift_tracing::info!(
            component = "global",
            operation = "global.state",
            state = "available",
            "global service state changed"
        ),
        RouteState::Unavailable { class, .. } => rift_tracing::warn!(
            component = "global",
            operation = "global.state",
            state = "unavailable",
            failure_class = failure_class_label(class),
            "global service state changed"
        ),
    }
}

fn failure_class_label(class: GlobalFailureClass) -> &'static str {
    match class {
        GlobalFailureClass::Connection => "connection",
        GlobalFailureClass::Timeout => "timeout",
        GlobalFailureClass::RetryExhausted => "retry_exhausted",
        GlobalFailureClass::Authentication => "authentication",
        GlobalFailureClass::CredentialConfiguration => "credential_configuration",
        GlobalFailureClass::NonSuccessResponse => "non_success_response",
        GlobalFailureClass::InvalidResponse => "invalid_response",
        GlobalFailureClass::ResponseTruncated => "response_truncated",
        GlobalFailureClass::CorpusRevision => "corpus_revision",
        GlobalFailureClass::RequiredFieldSet => "required_field_set",
    }
}

// A read's context, its requested packages applied, holds at most the dependency
// context's own bound, so every resolution request fits the compiled entry bound the
// client holds it to; the route cuts it again at a smaller bound the capabilities advertise.
const _: () = assert!(rift_dependency::PACKAGES_MAX <= rift_cloud_client::DEPENDENCY_ENTRIES_MAX);

fn resolution_request(context: &DependencyContext) -> ContextRequest {
    ContextRequest {
        entries: context
            .entries()
            .iter()
            .filter(|entry| registry_resolution_entry(entry))
            .map(wire_context_entry)
            .collect(),
    }
}

fn registry_resolution_entry(entry: &PackageContextEntry) -> bool {
    entry.availability == PackageAvailability::Canonical && entry.registry.is_some()
}

fn wire_context_entry(entry: &PackageContextEntry) -> WireContextEntry {
    WireContextEntry {
        availability: WireAvailability::Canonical,
        manager: entry.manager.clone(),
        registry: entry.registry.clone(),
        name: entry.name.clone(),
        requirement: entry.requirement.clone(),
        version: entry.version.clone(),
    }
}

/// One entry the resolution named, as a context entry. The client sends canonical entries
/// alone and refuses an answered entry it did not send, so the entry is canonical.
fn protocol_context_entry(entry: WireContextEntry) -> PackageContextEntry {
    PackageContextEntry {
        manager: entry.manager,
        registry: entry.registry,
        name: entry.name,
        version: entry.version,
        requirement: entry.requirement,
        availability: PackageAvailability::Canonical,
    }
}

fn resolved_route(
    context: &Arc<DependencyContext>,
    client: GlobalClient,
    resolution: rift_cloud_client::ContextResponse,
    observation: Arc<StdMutex<Option<ServiceState>>>,
) -> GlobalRoute {
    let substituted = resolution
        .substitutions()
        .into_iter()
        .map(|substitution| SubstitutedEntry {
            entry: protocol_context_entry(substitution.requested),
            package: protocol_package_identity(substitution.served),
        })
        .collect();
    let mut remote_packages = Vec::new();
    for package in resolution.available_exact {
        push_distinct_package(&mut remote_packages, package);
    }
    for resolved in resolution.resolved_requirements {
        push_distinct_package(&mut remote_packages, resolved.package);
    }
    let missing_exact = resolution
        .missing_exact
        .into_iter()
        .map(protocol_package_identity)
        .collect();
    let missing_requirements = resolution
        .missing_requirements
        .into_iter()
        .map(protocol_context_entry)
        .collect();
    GlobalRoute {
        client: Some(client),
        remote_packages,
        context: Arc::clone(context),
        missing_exact,
        missing_requirements,
        substituted,
        state: RouteState::Available,
        unadvertised_feature: None,
        observation,
    }
}

fn push_distinct_package(packages: &mut Vec<WirePackageIdentity>, candidate: WirePackageIdentity) {
    if packages.iter().any(|held| {
        held.manager == candidate.manager
            && held.registry == candidate.registry
            && held.name == candidate.name
            && held.version == candidate.version
    }) {
        return;
    }
    packages.push(candidate);
}

fn protocol_package_identity(package: WirePackageIdentity) -> PackageIdentity {
    PackageIdentity {
        manager: package.manager,
        registry: package.registry,
        name: package.name,
        version: package.version,
    }
}

fn client_field<'a>(error: &'a RiftError, key: &str) -> Option<&'a str> {
    error.fields().iter().find_map(|field| {
        if field.key() != key {
            return None;
        }
        match field.value() {
            rift_error::ErrorValue::Display(value) => Some(value.as_str()),
            _ => None,
        }
    })
}

fn failure_state(error: &RiftError) -> RouteState {
    let (kind, class) = match error.slug().as_str() {
        "rift.client.configuration_invalid" => match client_field(error, "field") {
            Some("enabled") => return RouteState::Disabled,
            Some("feature") => (FailureKind::Response, GlobalFailureClass::InvalidResponse),
            Some("token" | "token_env") => (
                FailureKind::Api,
                GlobalFailureClass::CredentialConfiguration,
            ),
            _ => (FailureKind::Api, GlobalFailureClass::InvalidResponse),
        },
        "rift.client.request_cancelled" => (FailureKind::Api, GlobalFailureClass::Timeout),
        "rift.client.request_failed" => {
            if client_field(error, "reason") == Some("global request deadline elapsed") {
                (FailureKind::Api, GlobalFailureClass::Timeout)
            } else {
                (FailureKind::Api, GlobalFailureClass::Connection)
            }
        }
        "rift.client.body_limit" if client_field(error, "direction") == Some("response") => {
            (FailureKind::Response, GlobalFailureClass::ResponseTruncated)
        }
        "rift.client.response_invalid" => match client_field(error, "field") {
            Some("corpus_revision" | "revision") => {
                (FailureKind::Publication, GlobalFailureClass::CorpusRevision)
            }
            Some("required_search_fields") => (
                FailureKind::Publication,
                GlobalFailureClass::RequiredFieldSet,
            ),
            _ => (FailureKind::Response, GlobalFailureClass::InvalidResponse),
        },
        "rift.client.remote_permission_denied" => {
            (FailureKind::Api, GlobalFailureClass::Authentication)
        }
        "rift.client.remote_unavailable"
            if matches!(client_field(error, "status"), Some("429" | "503" | "504")) =>
        {
            (FailureKind::Api, GlobalFailureClass::RetryExhausted)
        }
        "rift.client.remote_failed" | "rift.client.remote_unavailable" => {
            (FailureKind::Api, GlobalFailureClass::NonSuccessResponse)
        }
        _ => (FailureKind::Response, GlobalFailureClass::InvalidResponse),
    };
    RouteState::Unavailable { kind, class }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::error::Error as _;
    use std::sync::{Arc, Mutex};

    use super::{
        DocumentIdentity, FailureKind, GlobalRoute, RouteState, SearchHit, SearchHitTarget,
        ServiceState, failure_state, page_window, search_hit_key, search_request,
    };
    use rift_dependency::DependencyContext;
    use rift_error::RiftError;
    use rift_error::errors;
    use rift_protocol::read::GlobalFailureClass;
    use rift_ranking::{ParsedQuery, QueryPhase};
    use rift_tracing::{ScopedRecorder, SeriesValue};

    /// A `/v1/context` answer: `resolution` with the capabilities every read respects.
    fn context_answer(mut resolution: serde_json::Value) -> serde_json::Value {
        resolution["bounds"] = serde_json::json!({
            "supported_package_managers": ["cargo", "npm"],
            "edge_features": [],
            "supported_features": ["context", "search", "symbols"],
            "analyzer_revision": "analyzer-v1",
            "corpus_revision": "corpus-v1",
            "required_search_fields": ["name", "qualified_name", "documentation", "signature"],
            "bounds": {
                "request_body_bytes_max": 1_048_576, "response_body_bytes_max": 1_048_576,
                "dependency_entries_max": 100, "query_bytes_max": 4096, "query_terms_max": 32,
                "query_term_bytes_max": 256, "identifiers_max": 16, "identifier_bytes_max": 4096,
                "packages_max": 100, "page_limit_min": 1, "page_limit_max": 100,
                "page_limit_default": 10, "candidate_pool_max": 100,
                "warnings_max": 32, "source_bytes_max": 1_048_576
            }
        });
        resolution
    }

    #[test]
    fn client_failures_map_to_bounded_warning_classes() {
        assert_eq!(
            failure_state(
                &errors::client::request_failed()
                    .operation("global read")
                    .reason("global connection failed")
                    .error()
            ),
            super::RouteState::Unavailable {
                kind: FailureKind::Api,
                class: GlobalFailureClass::Connection,
            }
        );
        assert_eq!(
            failure_state(
                &errors::client::response_invalid()
                    .operation("global read")
                    .field("corpus_revision")
                    .violation("field failed validation")
                    .status(200u16)
                    .error()
            ),
            super::RouteState::Unavailable {
                kind: FailureKind::Publication,
                class: GlobalFailureClass::CorpusRevision,
            }
        );
        assert_eq!(
            failure_state(
                &errors::client::remote_permission_denied()
                    .operation("global read")
                    .status(401u16)
                    .metadata(
                        serde_json::json!({
                            "status": 401, "content_type": null, "etag": null,
                            "cache_control": null, "www_authenticate": null,
                            "retry_after": null, "rate_limit_limit": null,
                            "rate_limit_remaining": null, "rate_limit_reset": null,
                        })
                        .to_string()
                    )
                    .error()
            ),
            super::RouteState::Unavailable {
                kind: FailureKind::Api,
                class: GlobalFailureClass::Authentication,
            }
        );
        assert_eq!(
            failure_state(
                &errors::client::configuration_invalid()
                    .field("feature")
                    .violation("global API does not advertise feature: patterns")
                    .error()
            ),
            super::RouteState::Unavailable {
                kind: FailureKind::Response,
                class: GlobalFailureClass::InvalidResponse,
            }
        );
    }

    #[test]
    fn search_request_preserves_query_members_and_phase() {
        let params: rift_protocol::read::SearchParams = serde_json::from_value(serde_json::json!({
            "query": "load config",
            "include": {"source": true, "providers": true}
        }))
        .expect("search fixture is valid");
        let query = ParsedQuery::parse("load config").expect("query fixture is valid");
        let precise = search_request(&params, &query, &[], QueryPhase::Precise);
        assert_eq!(precise.query.as_deref(), Some("load config"));
        let terms = precise.terms.as_ref().expect("lexical terms retained");
        assert_eq!(terms[0].text, "load");
        assert!(!terms[0].prefix);
        let broad = search_request(&params, &query, &[], QueryPhase::Broad);
        assert!(
            broad
                .terms
                .as_ref()
                .expect("lexical terms retained")
                .iter()
                .all(|term| term.prefix)
        );
        assert_eq!(
            broad.include,
            Some(rift_cloud_client::PackageSearchRequestInclude {
                source: Some(true),
                providers: Some(true)
            })
        );
    }

    #[test]
    fn documentation_requests_preserve_targets_and_symbol_includes() {
        use rift_cloud_client::PackageSearchRequestTarget;

        let query = ParsedQuery::parse("compass").expect("query");
        for (target, expected) in [
            ("symbol", None),
            ("file", None),
            (
                "documentation",
                Some(PackageSearchRequestTarget::Documentation),
            ),
            ("all", Some(PackageSearchRequestTarget::All)),
        ] {
            let params = serde_json::from_value(serde_json::json!({
                "query": "compass", "target": target
            }))
            .expect("search request");
            assert_eq!(
                search_request(&params, &query, &[], QueryPhase::Precise).target,
                expected
            );
        }
        let mut params: rift_protocol::symbol_read::ExactSymbolParams = authored_example();
        params.include = rift_protocol::read::SymbolInclude {
            documentation: true,
            history: true,
        };
        let encoded = serde_json::to_value(&params).expect("canonical symbol request");
        assert_eq!(encoded["fqdn"], params.fqdn.as_str());
        assert!(encoded.get("name").is_none());
        assert_eq!(
            encoded["include"],
            serde_json::json!({"documentation": true, "history": true})
        );
    }

    #[tokio::test]
    async fn file_search_returns_no_remote_candidates_with_a_disabled_client() {
        let client = rift_cloud_client::GlobalClient::new(rift_cloud_client::Config {
            enabled: false,
            token_env: String::new(),
            ..rift_cloud_client::Config::default()
        })
        .expect("disabled client");
        let params = serde_json::from_value(serde_json::json!({
            "query": "compass", "target": "file"
        }))
        .expect("file search request");
        let query = ParsedQuery::parse("compass").expect("query");
        let candidates = super::captured_package_search(&client, &params, &query, &[])
            .await
            .expect("file search does not call remote client");
        assert_eq!(
            candidates.candidates,
            super::GlobalSearchCandidates::default()
        );
        assert!(candidates.publication.is_none());
    }

    /// A search carrying no `pattern` has no package matches to ask for, so it answers none
    /// without a request: the disabled client would refuse one.
    #[tokio::test]
    async fn a_search_without_a_pattern_returns_no_package_matches_with_a_disabled_client() {
        let client = rift_cloud_client::GlobalClient::new(rift_cloud_client::Config {
            enabled: false,
            token_env: String::new(),
            ..rift_cloud_client::Config::default()
        })
        .expect("disabled client");
        let params = serde_json::from_value(serde_json::json!({"query": "compass"}))
            .expect("query search request");
        let matches = super::package_patterns(&client, &params, &[])
            .await
            .expect("a search without a pattern does not call the remote client");
        assert_eq!(matches, super::GlobalPatternMatches::default());
    }

    /// One documentation search hit per block a two-paragraph `guide.txt` holds, in block
    /// order.
    fn documentation_hits() -> Vec<SearchHit> {
        let directory = tempfile::tempdir().expect("workspace");
        std::fs::write(directory.path().join("guide.txt"), "First.\n\nSecond.\n")
            .expect("documentation source");
        let index = rift_index::WorkspaceIndex::build(
            directory.path(),
            rift_index::WorkspaceIndexLimits::default(),
            &rift_core::SourceVisibility::default(),
            &rift_core::TextFileInclusion::new(vec!["guide.txt".to_owned()], 1024),
        )
        .expect("workspace index");
        let metadata = index.documentation().index();
        metadata
            .blocks
            .iter()
            .map(|block| {
                serde_json::from_value(serde_json::json!({
                    "hit": {"target": "documentation", "documentation": {
                        "documentation_revision": metadata.documentation_revision,
                        "block": block, "source": metadata.sources[0]
                    }},
                    "path": "guide.txt", "range": block.range, "line": block.line
                }))
                .expect("documentation hit")
            })
            .collect()
    }

    #[test]
    fn documentation_order_uses_block_identity() {
        let mut hits = documentation_hits();
        assert_eq!(hits.len(), 2);
        let mut expected: Vec<String> = hits
            .iter()
            .map(|hit| super::search_hit_key(hit).to_owned())
            .collect();
        expected.sort_unstable();
        for order in [super::ResultOrder::Identity, super::ResultOrder::Path] {
            hits.reverse();
            super::order_search_hits(&mut hits, order);
            assert_eq!(
                hits.iter().map(super::search_hit_key).collect::<Vec<_>>(),
                expected
            );
        }
    }

    /// The authored example `T`'s schema states, the value a caller sees documented.
    fn authored_example<T: schemars::JsonSchema + serde::de::DeserializeOwned>() -> T {
        let schema = schemars::schema_for!(T);
        let example = schema
            .get("examples")
            .and_then(|examples| examples.get(0))
            .cloned()
            .expect("the model states an example");
        serde_json::from_value(example).expect("the example is a value of the model")
    }

    /// `hit` with its symbol address replaced; a hit of another kind comes back unchanged.
    fn with_symbol_fqdn(hit: &SearchHit, identity: Option<&str>) -> SearchHit {
        let mut hit = hit.clone();
        if let SearchHitTarget::Symbol { symbol } = &mut hit.hit {
            symbol.fqdn = identity.map(|identity| {
                rift_protocol::read::SymbolFqdn::parse(identity).expect("canonical symbol FQDN")
            });
        }
        hit
    }

    /// Each kind of project hit ranks under the identity the fusion keys it by, and a merge
    /// beside no package candidate answers every one of them.
    #[test]
    fn merge_search_ranks_every_kind_of_project_hit() {
        use rift_protocol::read::{SearchParams, SearchResult, SourceUnitId};

        let example: SearchResult = authored_example();
        let unit = "rift://source/rift.sources.project/src/lib.rs";
        let mut unit_hit = example.results[0].clone();
        unit_hit.path = None;
        unit_hit.unit = Some(SourceUnitId(unit.to_owned()));
        let documentation_hit = documentation_hits().remove(0);
        let revision = "9c1d4e7a2b8f03d5e6a1c4b7d9e2f0a3b5c8d1e4";
        let commit_hit: SearchHit = serde_json::from_value(serde_json::json!({
            "hit": {"target": "commit", "commit": {
                "revision": revision,
                "message": "Bound comparisons at 512 changed paths\n",
                "message_truncated": false,
                "author": {"name": "Alice", "email": "alice@example.com"},
                "timestamp": "2026-09-22T14:03:11+02:00",
                "paths": ["crates/rift-server/src/change.rs"],
                "paths_truncated": false
            }}
        }))
        .expect("a commit hit");
        let block = search_hit_key(&documentation_hit).to_owned();
        let parsed_unit = rift_core::SourceUnitId::parse(unit).expect("a source unit");
        let unit_identity = DocumentIdentity::for_unit(&parsed_unit, "app/config/load_config")
            .expect("a unit identity");
        let block_identity =
            DocumentIdentity::for_documentation_block(&block).expect("a block identity");
        let hits = [
            example.results[0].clone(),
            unit_hit,
            example.results[1].clone(),
            documentation_hit,
            commit_hit,
        ];
        let expected = [
            "rift://symbol/local/~/rust/app/config#load_config",
            unit_identity.as_str(),
            "src/lib.rs",
            block_identity.as_str(),
            revision,
        ];

        for (hit, expected) in hits.iter().zip(expected) {
            let identity = super::ranking_identity(hit).expect("a project hit ranks");
            assert_eq!(identity.as_str(), expected);
        }
        let mut ordered = hits.to_vec();
        super::order_search_hits(&mut ordered, super::ResultOrder::Identity);
        let keys: Vec<&str> = ordered.iter().map(search_hit_key).collect();
        assert!(keys.is_sorted(), "{keys:?}");
        assert!(
            keys.contains(&revision),
            "a commit hit orders by its revision"
        );
        let request = serde_json::json!({"query": "load_config", "max_results": 10});
        let params: SearchParams = serde_json::from_value(request).expect("a search");
        let limit = rift_server::search_page_limit(&params).expect("an accepted limit");
        let local = SearchResult {
            view: None,
            revision: None,
            results: hits.to_vec(),
            pagination: example.pagination.clone(),
            warnings: Vec::new(),
        };
        let merged = super::merge_search(
            &params,
            limit,
            local,
            super::GlobalSearchCandidates::default(),
        )
        .expect("every project hit ranks");
        assert_eq!(merged.results.len(), hits.len());
    }

    /// A package candidate ranks under the column its match names, and under the qualified
    /// name when its match names no column the store holds.
    #[test]
    fn a_package_candidate_ranks_under_the_column_its_match_names() {
        use rift_protocol::read::{MatchedField, SearchResult};
        use rift_ranking::{FieldSet, SearchableField};

        let example: SearchResult = authored_example();
        let cases = [
            (MatchedField::Name, SearchableField::Name),
            (MatchedField::Signature, SearchableField::Signature),
            (MatchedField::Documentation, SearchableField::Documentation),
            (MatchedField::Content, SearchableField::FileContent),
            (MatchedField::Path, SearchableField::QualifiedName),
        ];
        for (matched, field) in cases {
            let mut hit = example.results[0].clone();
            hit.matched_by = vec![matched];
            assert_eq!(super::candidate_fields(&hit), FieldSet::of(field));
        }
    }

    /// A project search hit the merge cannot rank refuses the search as the server's own
    /// internal error, naming the hit, or its kind when it carries no identity.
    #[test]
    fn merge_search_refuses_a_project_hit_it_cannot_place() {
        use rift_protocol::read::{SearchParams, SearchResult, SourceUnitId};

        let example: SearchResult = authored_example();
        let symbol = &example.results[0];
        let undecodable = "rift://symbol/local/~/rust/app#%FF";
        let oversized = format!(
            "rift://symbol/local/~/rust/app#{}",
            "a".repeat(rift_ranking::IDENTITY_BYTES_MAX)
        );
        for invalid in [undecodable, oversized.as_str()] {
            let mut wire = serde_json::to_value(symbol).expect("symbol hit");
            wire["hit"]["symbol"]["fqdn"] = serde_json::json!(invalid);
            assert!(
                serde_json::from_value::<SearchHit>(wire).is_err(),
                "invalid symbol FQDN is refused before merging: {invalid}"
            );
        }
        let placed = "rift://symbol/local/~/rust/app/config#load_config";
        let with_unit = |hit: SearchHit, unit: &str| SearchHit {
            unit: Some(SourceUnitId(unit.to_owned())),
            ..hit
        };
        let mut pathless = example.results[1].clone();
        pathless.path = None;
        let cases = [
            (
                with_symbol_fqdn(symbol, None),
                "load_config",
                errors::mcp::project_hit_identity_missing::SLUG,
            ),
            (
                pathless,
                "file",
                errors::mcp::project_hit_identity_missing::SLUG,
            ),
            (
                with_unit(symbol.clone(), "not-a-rift-source-uri"),
                placed,
                errors::mcp::project_hit_unit_invalid::SLUG,
            ),
        ];
        let request = serde_json::json!({"query": "load_config"});
        let params: SearchParams = serde_json::from_value(request).expect("a search");
        let limit = rift_server::search_page_limit(&params).expect("an accepted limit");
        for (hit, label, slug) in cases {
            let local = SearchResult {
                view: None,
                revision: None,
                results: vec![hit],
                pagination: example.pagination.clone(),
                warnings: Vec::new(),
            };

            let error = super::merge_search(
                &params,
                limit,
                local,
                super::GlobalSearchCandidates::default(),
            )
            .expect_err("the merge cannot place the project hit");

            assert_eq!(error.slug(), slug);
            assert!(
                error
                    .context()
                    .any(|(key, value)| key == "hit" && value == label)
            );
            if slug == errors::mcp::project_hit_identity_refused::SLUG {
                assert!(
                    error.source().is_some(),
                    "refused project identity retains its source error"
                );
            }
        }
    }

    /// A read that sends `context` as it stands, requesting no packages.
    fn read_context(context: &Arc<DependencyContext>) -> super::ReadContext<'_> {
        super::ReadContext {
            context: Arc::clone(context),
            snapshot: context,
            requested: Cow::Borrowed(&[]),
        }
    }

    #[tokio::test]
    async fn repeated_bounded_resolution_shares_context_and_prepared_request()
    -> Result<(), RiftError> {
        let context = context_with_path_dependencies(7);
        let state = super::GlobalState::default();
        let read = read_context(&context);
        let (first_context, first_request) = state.prepared_resolution_request(&read, 2).await?;
        let (second_context, second_request) = state.prepared_resolution_request(&read, 2).await?;
        assert_eq!(first_context.entries().len(), 2);
        assert!(
            Arc::ptr_eq(&first_context, &second_context),
            "a repeated bounded read does not derive the context again"
        );
        assert!(
            Arc::ptr_eq(&first_request, &second_request),
            "a repeated read retains the request and encoded bytes"
        );
        Ok(())
    }

    #[test]
    fn distinct_packages_keep_registry_owners() {
        let package = |registry: &str| rift_cloud_client::PackageIdentity {
            manager: "cargo".to_owned(),
            registry: registry.to_owned(),
            name: "demo".to_owned(),
            version: "1.0.0".to_owned(),
        };
        let public = package("crates.io");
        let other = package("registry.example/releases");
        let mut packages = Vec::new();
        super::push_distinct_package(&mut packages, public.clone());
        super::push_distinct_package(&mut packages, other.clone());
        super::push_distinct_package(&mut packages, public.clone());
        assert_eq!(packages, [public, other]);
    }

    #[tokio::test]
    async fn resolution_request_cache_invalidates_on_limit_snapshot_and_requested_packages()
    -> Result<(), RiftError> {
        let (recorder, _drain) = ScopedRecorder::builder()
            .install()
            .expect("the default filter parses");
        let labels = [("cache.name", "prepared_resolution")];
        let context = context_with_path_dependencies(7);
        let state = super::GlobalState::default();
        assert_eq!(
            recorder
                .metrics()
                .find("cache.entry.count", &labels)
                .map(rift_tracing::MetricSeries::value),
            Some(&SeriesValue::Sum(0.0)),
            "an empty prepared resolution cache reports zero entries"
        );
        let (_, first) = state
            .prepared_resolution_request(&read_context(&context), 2)
            .await?;
        assert_eq!(
            recorder
                .metrics()
                .find("cache.entry.count", &labels)
                .map(rift_tracing::MetricSeries::value),
            Some(&SeriesValue::Sum(1.0)),
            "a prepared request fills the one-entry cache"
        );
        let (_, raised) = state
            .prepared_resolution_request(&read_context(&context), 3)
            .await?;
        assert!(
            !Arc::ptr_eq(&first, &raised),
            "a changed advertised limit refills the cache"
        );
        let replacement = Arc::new((*context).clone());
        let (_, replaced) = state
            .prepared_resolution_request(&read_context(&replacement), 3)
            .await?;
        assert!(
            !Arc::ptr_eq(&raised, &replaced),
            "a replacement publication context refills the cache"
        );
        let requested = [rift_protocol::dependencies::RequestedPackage {
            manager: "cargo".to_owned(),
            registry: Some("crates.io".to_owned()),
            name: "tokio".to_owned(),
            version: Some("1.0.0".to_owned()),
        }];
        let requested_read = super::ReadContext {
            context: Arc::new(
                replacement.with_requested(&requested, rift_dependency::PACKAGES_MAX),
            ),
            snapshot: &replacement,
            requested: Cow::Borrowed(&requested),
        };
        let (bounded, named) = state
            .prepared_resolution_request(&requested_read, 3)
            .await?;
        assert!(
            !Arc::ptr_eq(&replaced, &named),
            "a changed package selection refills the cache"
        );
        assert!(bounded.entries().iter().any(|entry| entry.name == "tokio"));
        let next_read = super::ReadContext {
            context: Arc::new(
                replacement.with_requested(&requested, rift_dependency::PACKAGES_MAX),
            ),
            snapshot: &replacement,
            requested: Cow::Borrowed(&requested),
        };
        let (again, retained) = state.prepared_resolution_request(&next_read, 3).await?;
        assert!(
            Arc::ptr_eq(&bounded, &again),
            "the key follows the snapshot and selection, even when the read built another context"
        );
        assert!(Arc::ptr_eq(&named, &retained));
        assert_eq!(
            recorder
                .metrics()
                .find("cache.entry.count", &labels)
                .map(rift_tracing::MetricSeries::value),
            Some(&SeriesValue::Sum(1.0)),
            "cache hits and replacements keep one entry"
        );
        drop(state);
        assert!(
            recorder
                .metrics()
                .find("cache.entry.count", &labels)
                .is_none(),
            "dropping the cache owner unregisters its reading"
        );
        Ok(())
    }

    #[tokio::test]
    async fn replacing_resolution_request_releases_the_previous_bounded_context_and_bytes()
    -> Result<(), RiftError> {
        let context = context_with_path_dependencies(7);
        let state = super::GlobalState::default();
        let (bounded, prepared) = state
            .prepared_resolution_request(&read_context(&context), 2)
            .await?;
        let old_context = Arc::downgrade(&bounded);
        let old_request = Arc::downgrade(&prepared);
        drop(bounded);
        drop(prepared);
        let _replacement = state
            .prepared_resolution_request(&read_context(&context), 3)
            .await?;
        assert!(
            old_context.upgrade().is_none(),
            "only the latest bounded context remains retained"
        );
        assert!(
            old_request.upgrade().is_none(),
            "a replaced request releases its encoded bytes"
        );
        Ok(())
    }

    /// A context with nothing to resolve sends nothing: the route answers the service as
    /// available and builds no client.
    #[tokio::test]
    async fn a_context_with_nothing_to_resolve_routes_available_without_a_client() {
        let state = super::GlobalState::default();
        let configuration = rift_protocol::configuration::GlobalConfiguration::default();
        let context = Arc::new(DependencyContext::default());

        let route = state.route(&configuration, &read_context(&context)).await;

        assert_eq!(route.state, RouteState::Available);
        assert!(route.client.is_none());
        assert!(route.remote_packages.is_empty());
        assert!(route.warnings().is_empty());
    }

    /// A configuration the client refuses leaves the route unanswered: no client, and the
    /// API failure the read's warning names.
    #[tokio::test]
    async fn a_configuration_the_client_refuses_routes_unavailable_without_a_client() {
        let state = super::GlobalState::default();
        let configuration = rift_protocol::configuration::GlobalConfiguration {
            endpoint: "ftp://global.example.test/rift/rest".to_owned(),
            ..rift_protocol::configuration::GlobalConfiguration::default()
        };
        let context = context_with_path_dependencies(0);

        let route = state.route(&configuration, &read_context(&context)).await;

        let route_state = route.state;
        assert!(
            matches!(
                route_state,
                RouteState::Unavailable {
                    kind: FailureKind::Api,
                    ..
                }
            ),
            "{route_state:?}"
        );
        assert!(route.client.is_none());
        assert!(route.remote_packages.is_empty());
    }

    /// Each page warning reaches the caller as a `global_page_warning` naming its code. A
    /// code the page contract does not define, `requirement_unsatisfied` among them, is
    /// `unknown`, and a warning repeated across pages lands once.
    #[test]
    fn page_warnings_name_each_code_once() {
        use rift_cloud_client::{Warning, WarningCode};
        use rift_protocol::read::{GlobalPageWarningCode, ReadWarning};

        let codes = [
            (
                WarningCode::QueryNarrowed,
                GlobalPageWarningCode::QueryNarrowed,
            ),
            (
                WarningCode::SourceTruncated,
                GlobalPageWarningCode::SourceTruncated,
            ),
            (
                WarningCode::PublicationChanged,
                GlobalPageWarningCode::PublicationChanged,
            ),
            (
                WarningCode::FeatureUnavailable,
                GlobalPageWarningCode::FeatureUnavailable,
            ),
            (
                WarningCode::ResultTruncated,
                GlobalPageWarningCode::ResultTruncated,
            ),
            (
                WarningCode::RequirementUnsatisfied,
                GlobalPageWarningCode::Unknown,
            ),
            (WarningCode::Unknown, GlobalPageWarningCode::Unknown),
        ];
        let received: Vec<Warning> = codes
            .iter()
            .map(|(code, _)| Warning {
                code: code.clone(),
                detail: Some(code.to_string()),
                ..Warning::default()
            })
            .collect();
        let mut repeated = received.clone();
        repeated.extend(received);

        let expected: Vec<ReadWarning> = codes
            .into_iter()
            .map(|(code, warning_code)| ReadWarning::GlobalPageWarning {
                warning_code,
                detail: Some(code.to_string()),
            })
            .collect();
        assert_eq!(super::page_warnings(repeated), expected);
    }

    #[test]
    fn page_window_reports_empty_page_after_last_page() {
        let (page, pagination) = page_window(vec![1, 2, 3], 4, 2);
        assert!(page.is_empty());
        assert_eq!(pagination.page, 4);
        assert_eq!(pagination.pages, 2);
    }

    #[test]
    fn service_state_transition_is_logged_once_and_redacted() {
        let observation = Arc::new(Mutex::new(None::<ServiceState>));
        let route = GlobalRoute::unanswered(
            &Arc::new(DependencyContext::default()),
            RouteState::Unavailable {
                kind: FailureKind::Api,
                class: GlobalFailureClass::Connection,
            },
            observation,
        );

        let (recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .install()
            .expect("the default filter parses");
        route.record_observation();
        route.record_observation();
        drop(recorder);

        let records = drain.queued_records();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].operation(), "global.state");
        assert!(records[0].fields().contains("unavailable"));
        assert!(records[0].fields().contains("connection"));
        assert!(!records[0].fields().contains("https://"));
        assert!(!records[0].fields().contains("token"));
        assert!(!records[0].fields().contains("private-package"));
    }

    /// Inputs holding no file and running no program: every probe fails.
    struct NothingInputs;

    impl rift_dependency::StaticInputs for NothingInputs {
        fn read_file(
            &mut self,
            _path: &std::path::Path,
            _bytes_max: u64,
        ) -> rift_dependency::FileObservation {
            rift_dependency::FileObservation::Absent
        }
    }

    impl rift_dependency::ContextInputs for NothingInputs {
        fn run(
            &mut self,
            command: &rift_dependency::ToolchainCommand,
        ) -> Result<rift_dependency::CommandOutput, rift_dependency::CommandFailure> {
            Err(rift_dependency::CommandFailure {
                program: command.program.to_owned(),
                reason: "not on PATH".to_owned(),
            })
        }
    }

    #[test]
    fn package_resolution_keeps_runtime_entries_in_the_workspace_context() {
        use rift_dependency::{StandardLibrary, StandardLibraryRequest, standard_library_answer};
        use rift_protocol::dependencies::ConfiguredPackage;

        // The operator's list stands in for a lockfile pinning `typescript`.
        let configured = [ConfiguredPackage {
            manager: "npm".to_owned(),
            registry: Some("npmjs.org".to_owned()),
            name: "typescript".to_owned(),
            version: Some("5.9.3".to_owned()),
            requirement: None,
        }];
        let mut context = rift_dependency::resolve_context(
            std::path::Path::new("/workspace"),
            &[],
            &[],
            &mut NothingInputs,
            &configured,
        );
        let answer = standard_library_answer(
            &StandardLibraryRequest {
                root: std::path::Path::new("/workspace"),
                libraries: &[StandardLibrary::Rust, StandardLibrary::Node],
                execution: true,
            },
            &mut NothingInputs,
        );
        context.add_standard_libraries(answer);

        let request = super::resolution_request(&context);

        let sent: Vec<(String, String, Option<String>, Option<String>)> = request
            .entries
            .iter()
            .map(|entry| {
                (
                    entry.manager.clone(),
                    entry.name.clone(),
                    entry.version.clone(),
                    entry.requirement.clone(),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [(
                "npm".to_owned(),
                "typescript".to_owned(),
                Some("5.9.3".to_owned()),
                None
            )]
        );
        let runtimes: Vec<_> = context
            .entries()
            .iter()
            .filter(|entry| entry.manager == rift_dependency::STANDARD_LIBRARY_MANAGER)
            .map(|entry| entry.name.as_str())
            .collect();
        assert_eq!(runtimes, ["node", "rust"]);
        let degraded: Vec<&str> = context
            .degradations()
            .iter()
            .map(|degradation| degradation.resolver.as_str())
            .collect();
        assert_eq!(degraded, ["stdlib/rust", "stdlib/node"]);
    }

    /// Inputs holding `files`, each under its absolute path, and running no program.
    struct RecordedFiles(Vec<(std::path::PathBuf, String)>);

    impl rift_dependency::StaticInputs for RecordedFiles {
        fn read_file(
            &mut self,
            path: &std::path::Path,
            _bytes_max: u64,
        ) -> rift_dependency::FileObservation {
            self.0.iter().find(|(held, _)| held == path).map_or(
                rift_dependency::FileObservation::Absent,
                |(_, content)| rift_dependency::FileObservation::Bytes {
                    bytes: content.clone().into_bytes(),
                    identity: rift_core::FileIdentity::Blob {
                        id: rift_core::GitBlobId::from_bytes([1; 20]),
                        length: content.len() as u64,
                    },
                },
            )
        }
    }

    /// A context whose manifest depends on `count` crates by paths outside the workspace,
    /// and whose Rust standard library probe fails.
    /// A package read naming no revision reads the one release the dependency context pins
    /// for that package, and names none when the context pins none or several, or the owner is
    /// a runtime.
    #[test]
    fn a_package_read_without_a_revision_selects_the_one_pinned_release() {
        use rift_protocol::dependencies::RequestedPackage;
        use rift_protocol::identity::SymbolNamespace;
        let pinned = |packages: &[(&str, Option<&str>)]| {
            let requested = packages
                .iter()
                .map(|(name, version)| RequestedPackage {
                    manager: "cargo".to_owned(),
                    registry: Some("crates.io".to_owned()),
                    name: (*name).to_owned(),
                    version: version.map(str::to_owned),
                })
                .collect::<Vec<_>>();
            DependencyContext::default().with_requested(&requested, rift_dependency::PACKAGES_MAX)
        };
        let owner = SymbolNamespace::Package {
            manager: "cargo".to_owned(),
            registry: "crates.io".to_owned(),
            name: "demo".to_owned(),
        };
        let release = |context: &DependencyContext, owner: &SymbolNamespace| {
            context
                .select_release(&owner.address_namespace(), None)
                .ok()
                .flatten()
                .map(|revision| revision.to_string())
        };
        assert_eq!(
            release(&pinned(&[("demo", Some("1.0.0"))]), &owner).as_deref(),
            Some("rift://revision/cargo/demo@1.0.0")
        );
        let several = pinned(&[("demo", Some("1.0.0")), ("demo", Some("2.0.0"))]);
        assert_eq!(several.entries().len(), 2, "{:?}", several.entries());
        for context in [
            pinned(&[("demo", None)]),
            pinned(&[("other", Some("1.0.0"))]),
            several,
        ] {
            assert_eq!(release(&context, &owner), None, "{:?}", context.entries());
        }
        let requested = |registry: &str| RequestedPackage {
            manager: "cargo".to_owned(),
            registry: Some(registry.to_owned()),
            name: "demo".to_owned(),
            version: Some("1.0.0".to_owned()),
        };
        let two_origins = DependencyContext::default().with_requested(
            &[requested("crates.io"), requested("mirror.example")],
            rift_dependency::PACKAGES_MAX,
        );
        assert_eq!(release(&two_origins, &owner), None);
        let selected = super::Registry::parse("mirror.example").expect("registry");
        assert_eq!(
            two_origins
                .select_release(&owner.address_namespace(), Some(&selected))
                .expect("explicit registry")
                .map(|release| release.to_string())
                .as_deref(),
            Some("rift://revision/cargo/demo@1.0.0")
        );
        let runtime = SymbolNamespace::Runtime {
            runtime: "cpython".to_owned(),
        };
        assert_eq!(release(&pinned(&[("demo", Some("1.0.0"))]), &runtime), None);
    }

    fn context_with_path_dependencies(count: usize) -> Arc<DependencyContext> {
        use std::fmt::Write as _;

        use rift_dependency::{StandardLibrary, StandardLibraryRequest, standard_library_answer};

        let root = std::path::Path::new("/workspace");
        let mut manifest =
            "[package]\nname = \"probe\"\nversion = \"0.1.0\"\n\n[dependencies]\n".to_owned();
        let mut lockfile =
            "version = 4\n\n[[package]]\nname = \"probe\"\nversion = \"0.1.0\"\n".to_owned();
        for index in 0..count {
            writeln!(
                manifest,
                "outside{index:02} = {{ path = \"../outside{index:02}\" }}"
            )
            .expect("a String takes every write");
            write!(
                lockfile,
                "\n[[package]]\nname = \"outside{index:02}\"\nversion = \"0.1.0\"\n"
            )
            .expect("a String takes every write");
        }
        let mut inputs = RecordedFiles(vec![
            (root.join("Cargo.toml"), manifest),
            (root.join("Cargo.lock"), lockfile),
        ]);
        let visible = [
            rift_protocol::read::ProjectPath("Cargo.lock".to_owned()),
            rift_protocol::read::ProjectPath("Cargo.toml".to_owned()),
        ];
        let mut context = rift_dependency::resolve_context(
            root,
            &visible,
            rift_dependency::resolvers(),
            &mut inputs,
            &[],
        );
        context.add_standard_libraries(standard_library_answer(
            &StandardLibraryRequest {
                root,
                libraries: &[StandardLibrary::Rust],
                execution: true,
            },
            &mut NothingInputs,
        ));
        Arc::new(context)
    }

    fn warning_codes(route: &GlobalRoute) -> Vec<String> {
        route
            .warnings()
            .iter()
            .map(|warning| {
                serde_json::to_value(warning).expect("a warning serializes")["code"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }

    /// The global warning opens the list, then the degraded probe, each entry no public
    /// registry serves, and each package the publication lacks, in that order.
    #[test]
    fn route_warnings_order_the_global_state_then_degraded_unavailable_and_absent() {
        let context = context_with_path_dependencies(2);
        let mut route =
            GlobalRoute::unanswered(&context, RouteState::Disabled, Arc::new(Mutex::new(None)));
        route
            .missing_exact
            .push(rift_protocol::read::PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "absent".to_owned(),
                version: "1.0.0".to_owned(),
            });

        assert_eq!(
            warning_codes(&route),
            [
                "global_access_disabled",
                "package_context_degraded",
                "package_unavailable",
                "package_unavailable",
                "package_absent",
            ]
        );
        let warnings = route.warnings();
        let rift_protocol::read::ReadWarning::PackageUnavailable { entry, reason } = &warnings[2]
        else {
            panic!("the third warning names an unserved entry: {warnings:#?}");
        };
        assert_eq!(entry.name, "outside00");
        assert_eq!(
            Some(reason.as_str()),
            rift_protocol::dependencies::PackageAvailability::Path.unavailable_reason()
        );
    }

    /// A package read over a context whose read failed warns `package_context_degraded`
    /// with resolver `context` and the failure as its reason.
    #[test]
    fn route_warnings_name_a_failed_context_read() {
        let reason = "the dependency context could not be read: the fixture reader fails";
        let context = Arc::new(DependencyContext::unavailable(reason.to_owned()));
        let route =
            GlobalRoute::unanswered(&context, RouteState::Disabled, Arc::new(Mutex::new(None)));

        assert_eq!(
            route.warnings()[1..],
            [rift_protocol::read::ReadWarning::PackageContextDegraded {
                resolver: "context".to_owned(),
                reason: reason.to_owned(),
            }]
        );
    }

    /// A read that asked the global API for no package facts of its own carries the service
    /// state alone: none of the context's own warnings.
    #[test]
    fn service_warnings_name_the_service_state_alone() {
        let context = context_with_path_dependencies(2);
        let disabled =
            GlobalRoute::unanswered(&context, RouteState::Disabled, Arc::new(Mutex::new(None)));
        assert_eq!(
            disabled.service_warnings(),
            [rift_protocol::read::ReadWarning::GlobalAccessDisabled]
        );
        let available =
            GlobalRoute::unanswered(&context, RouteState::Available, Arc::new(Mutex::new(None)));
        assert!(available.service_warnings().is_empty());
        let mut unadvertised = available;
        unadvertised.discard_remote(
            &errors::client::configuration_invalid()
                .field("feature")
                .violation("global API does not advertise feature: declarations")
                .error(),
        );
        let codes: Vec<String> = unadvertised
            .service_warnings()
            .iter()
            .map(|warning| {
                serde_json::to_value(warning).expect("warning serializes")["code"].to_string()
            })
            .collect();
        assert_eq!(codes, ["\"global_page_warning\""]);
    }

    fn position(name: &str, line: u64) -> super::CalleePosition {
        super::CalleePosition {
            unit: format!("rift://source/pypi/{name}/~/{name}/core.py"),
            revision: format!("rift://revision/pypi/{name}@1.0.0"),
            origin: Some(super::Registry::parse("pypi.org").expect("origin").into()),
            line,
            character: 4,
        }
    }

    /// Positions batch into one request per encoding, each position once in the order met.
    #[test]
    fn positions_batch_once_per_encoding() {
        use rift_cloud_client::PackageDeclarationRequestPositionEncoding as Encoding;

        let requests = super::batched_positions([
            (Encoding::Utf16, position("greeting", 0)),
            (Encoding::Utf8, position("greeting", 0)),
            (Encoding::Utf16, position("greeting", 0)),
            (Encoding::Utf16, position("other", 3)),
        ]);
        let batched: Vec<(
            rift_protocol::source_read::PositionEncoding,
            Vec<(String, u64)>,
        )> = requests
            .into_iter()
            .map(|request| {
                let positions = request
                    .positions
                    .into_iter()
                    .map(|position| (position.unit.to_string(), position.line))
                    .collect();
                (request.position_encoding, positions)
            })
            .collect();
        assert_eq!(
            batched,
            [
                (
                    rift_protocol::source_read::PositionEncoding::Utf16,
                    vec![
                        ("rift://source?namespace=pypi&registry=pypi.org&package=greeting&revision=1.0.0&path=greeting/core.py".to_owned(), 0),
                        ("rift://source?namespace=pypi&registry=pypi.org&package=other&revision=1.0.0&path=other/core.py".to_owned(), 3)
                    ]
                ),
                (
                    rift_protocol::source_read::PositionEncoding::Utf8,
                    vec![("rift://source?namespace=pypi&registry=pypi.org&package=greeting&revision=1.0.0&path=greeting/core.py".to_owned(), 0)]
                ),
            ]
        );
        assert!(super::batched_positions([]).is_empty());
    }

    /// A request stops taking positions at the positions bound.
    #[test]
    fn positions_past_the_bound_stay_unasked() {
        use rift_cloud_client::PackageDeclarationRequestPositionEncoding as Encoding;

        let lines = 0..=u64::try_from(rift_cloud_client::DECLARATION_POSITIONS_MAX)
            .expect("the bound fits a line");
        let requests = super::batched_positions(
            lines.map(|line| (Encoding::Utf8, position("greeting", line))),
        );
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].positions.len(),
            rift_cloud_client::DECLARATION_POSITIONS_MAX
        );
        assert_eq!(
            requests[0].positions.last().map(|position| position.line),
            u64::try_from(rift_cloud_client::DECLARATION_POSITIONS_MAX - 1).ok()
        );
    }

    fn package(
        manager: &str,
        registry: &str,
        name: &str,
        version: &str,
    ) -> rift_protocol::read::PackageIdentity {
        rift_protocol::read::PackageIdentity {
            manager: manager.to_owned(),
            registry: registry.to_owned(),
            name: name.to_owned(),
            version: version.to_owned(),
        }
    }

    /// Each substitution the resolution names warns `package_substituted` after the absent
    /// packages: an exact version answered at another release, and a requirement answered
    /// outside its range. A requirement answered inside its range warns nothing, and a
    /// remote lane discarded after the resolution drops the substitutions with it.
    #[test]
    fn resolved_substitutions_warn_until_the_remote_lane_is_discarded() {
        use rift_protocol::dependencies::{
            PackageAvailability, PackageContextEntry, PackageSelector,
        };
        use rift_protocol::read::ReadWarning;

        let client = rift_cloud_client::GlobalClient::new(rift_cloud_client::Config {
            enabled: false,
            token_env: String::new(),
            ..rift_cloud_client::Config::default()
        })
        .expect("disabled client");
        let resolution: rift_cloud_client::ContextResponse =
            serde_json::from_value(context_answer(serde_json::json!({
                "available_exact": [],
                "resolved_requirements": [
                    {
                        "entry": {"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.3",
                                  "availability": "canonical"},
                        "package": {"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.2"}
                    },
                    {
                        "entry": {"manager": "npm", "registry": "npmjs.org", "name": "typescript", "requirement": "~5.7.2",
                                  "availability": "canonical"},
                        "package": {"manager": "npm", "registry": "npmjs.org", "name": "typescript", "version": "5.9.3"}
                    },
                    {
                        "entry": {"manager": "npm", "registry": "npmjs.org", "name": "react", "requirement": "^19",
                                  "availability": "canonical"},
                        "package": {"manager": "npm", "registry": "npmjs.org", "name": "react", "version": "19.1.0"}
                    }
                ],
                "missing_exact": [{"manager": "cargo", "registry": "crates.io", "name": "absent", "version": "1.0.0"}],
                "missing_requirements": [],
                "warnings": [{
                    "code": "requirement_unsatisfied",
                    "detail": "npm/typescript ~5.7.2 answered by 5.9.3"
                }]
            })))
            .expect("resolution fixture");
        let mut route = super::resolved_route(
            &Arc::new(DependencyContext::default()),
            client,
            resolution,
            Arc::new(Mutex::new(None)),
        );

        assert_eq!(
            route.remote_packages.len(),
            3,
            "every answering release is read"
        );
        assert_eq!(
            warning_codes(&route),
            [
                "package_absent",
                "package_substituted",
                "package_substituted"
            ]
        );
        let substituted = |entry, served| ReadWarning::PackageSubstituted {
            entry,
            package: served,
        };
        assert_eq!(
            route.warnings()[1..],
            [
                substituted(
                    PackageContextEntry {
                        registry: Some("crates.io".to_owned()),
                        ..PackageContextEntry::new(
                            "cargo",
                            "demo",
                            PackageSelector::Version("1.0.3".to_owned()),
                            PackageAvailability::Canonical,
                        )
                    },
                    package("cargo", "crates.io", "demo", "1.0.2"),
                ),
                substituted(
                    PackageContextEntry {
                        registry: Some("npmjs.org".to_owned()),
                        ..PackageContextEntry::new(
                            "npm",
                            "typescript",
                            PackageSelector::Requirement("~5.7.2".to_owned()),
                            PackageAvailability::Canonical,
                        )
                    },
                    package("npm", "npmjs.org", "typescript", "5.9.3"),
                ),
            ]
        );

        route.discard_remote(
            &errors::client::request_failed()
                .operation("global read")
                .reason("global connection failed")
                .error(),
        );
        assert_eq!(warning_codes(&route), ["global_api_unavailable"]);
    }

    /// A remote lane the global API does not advertise drops the lane alone: the read warns
    /// `feature_unavailable` naming the feature, the resolution's own warnings stand, and
    /// the route reads no package.
    #[test]
    fn an_unadvertised_feature_keeps_the_resolution_warnings() {
        use rift_protocol::read::ReadWarning;

        let client = rift_cloud_client::GlobalClient::new(rift_cloud_client::Config {
            enabled: false,
            token_env: String::new(),
            ..rift_cloud_client::Config::default()
        })
        .expect("disabled client");
        let resolution: rift_cloud_client::ContextResponse =
            serde_json::from_value(context_answer(serde_json::json!({
                "available_exact": [{"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"}],
                "resolved_requirements": [],
                "missing_exact": [{"manager": "cargo", "registry": "crates.io", "name": "absent", "version": "1.0.0"}],
                "missing_requirements": []
            })))
            .expect("resolution fixture");
        let mut route = super::resolved_route(
            &Arc::new(DependencyContext::default()),
            client,
            resolution,
            Arc::new(Mutex::new(None)),
        );

        route.discard_remote(
            &errors::client::configuration_invalid()
                .field("feature")
                .violation("global API does not advertise feature: patterns")
                .error(),
        );

        assert!(route.client.is_none());
        assert!(route.remote_packages.is_empty());
        assert_eq!(route.state, RouteState::Available);
        assert_eq!(
            warning_codes(&route),
            ["global_page_warning", "package_absent"]
        );
        assert_eq!(
            route.warnings()[0],
            ReadWarning::GlobalPageWarning {
                warning_code: rift_protocol::read::GlobalPageWarningCode::FeatureUnavailable,
                detail: Some(
                    "the global API does not advertise the `patterns` feature, so no package \
                     answers this read"
                        .to_owned()
                ),
            }
        );
    }

    /// A package declaration holding two matches answers once, at its first, and `target`
    /// selects the file hits, the declaration hits, or both. The package matches follow the
    /// project's, the page warnings follow the project's warnings, and the merged set pages
    /// under the request's `limit`.
    #[test]
    fn merged_patterns_answer_each_package_declaration_once_after_the_project() {
        use rift_protocol::read::{Pagination, ReadWarning, SearchHit, SearchParams, SearchResult};
        use serde_json::json;

        let unit = "rift://source/cargo/demo/~/src/lib.rs";
        let package = json!({"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"});
        let hit = |value: serde_json::Value| -> SearchHit {
            serde_json::from_value(value).expect("search hit fixture")
        };
        let file = |start: u64| {
            hit(json!({
                "hit": {"target": "file", "size": 45}, "matched_by": ["content"],
                "range": {"start": start, "end": start + 4}, "line": 1, "unit": unit
            }))
        };
        let declaration = hit(json!({
            "hit": {"target": "symbol", "symbol": {
                "fqdn": "rift://symbol/cargo/demo/~/rust/demo#helper_beacon",
                "language": "rust", "name": "helper_beacon", "kind": "function",
                "origin": {"location": "dependency", "package": package, "source_kind": "authored"}
            }},
            "matched_by": ["content"], "range": {"start": 0, "end": 25}, "line": 1, "unit": unit
        }));
        let project = hit(json!({
            "hit": {"target": "file", "size": 10}, "matched_by": ["content"],
            "range": {"start": 0, "end": 4}, "line": 1, "path": "src/lib.rs"
        }));
        let matched = |start: u64| rift_cloud_client::PackagePatternMatch {
            package: rift_protocol::read::PackageIdentity {
                manager: "cargo".to_owned(),
                registry: "crates.io".to_owned(),
                name: "demo".to_owned(),
                version: "1.0.0".to_owned(),
            },
            file: file(start),
            declaration: Some(declaration.clone()),
        };
        let merged = |request: serde_json::Value| {
            let params: SearchParams = serde_json::from_value(request).expect("search request");
            let local = SearchResult {
                view: None,
                revision: None,
                results: vec![project.clone()],
                pagination: Pagination::new(1, 10, 1),
                warnings: vec![ReadWarning::GlobalAccessDisabled],
            };
            let remote = super::GlobalPatternMatches {
                publication: None,
                matches: vec![matched(4), matched(14)],
                warnings: vec![ReadWarning::GlobalPageWarning {
                    warning_code: rift_protocol::read::GlobalPageWarningCode::ResultTruncated,
                    detail: None,
                }],
            };
            let limit = rift_server::search_page_limit(&params).expect("an accepted limit");
            super::merge_patterns(&params, limit, local, remote)
        };

        let all = merged(json!({"pattern": "beacon", "scope": "all", "target": "all"}));
        assert_eq!(
            all.results,
            [project.clone(), declaration.clone(), file(4), file(14)]
        );
        assert_eq!(all.warnings.len(), 2, "{:?}", all.warnings);
        assert_eq!(all.warnings[0], ReadWarning::GlobalAccessDisabled);
        let symbols = merged(json!({"pattern": "beacon", "scope": "all", "target": "symbol"}));
        assert_eq!(symbols.results, [project.clone(), declaration.clone()]);
        let files = merged(json!({"pattern": "beacon", "scope": "all", "target": "file"}));
        assert_eq!(files.results, [project.clone(), file(4), file(14)]);
        let second_page = merged(json!({
            "pattern": "beacon", "scope": "all", "target": "all", "max_results": 2, "page": 2
        }));
        assert_eq!(second_page.results, [file(4), file(14)]);
        assert_eq!(second_page.pagination.pages, 2);
    }

    /// A package answers one symbol hit per declaration holding a match, as a project
    /// does: a type declared in `src/task.rs` and extended by an `impl` in `src/facade.rs`
    /// answers twice, once per file, in (package, path, offset) order. A symbol with one
    /// declaration answers once, and repeated matches of one declaration collapse.
    #[test]
    fn merged_patterns_answer_each_package_declaration_of_one_symbol() {
        use rift_protocol::read::{Pagination, SearchHit, SearchParams, SearchResult};
        use serde_json::json;

        let facade = "rift://source/cargo/demo/~/src/facade.rs";
        let task = "rift://source/cargo/demo/~/src/task.rs";
        let package = json!({"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"});
        let hit = |value: serde_json::Value| -> SearchHit {
            serde_json::from_value(value).expect("search hit fixture")
        };
        let declaration = |name: &str, unit: &str, start: u64, end: u64| {
            hit(json!({
                "hit": {"target": "symbol", "symbol": {
                    "fqdn": format!("rift://symbol/cargo/demo/~/rust/demo#{name}"),
                    "language": "rust", "name": name, "kind": "struct",
                    "origin": {"location": "dependency", "package": package, "source_kind": "authored"}
                }},
                "matched_by": ["content"], "range": {"start": start, "end": end}, "line": 1,
                "unit": unit
            }))
        };
        let file = |unit: &str, start: u64| {
            hit(json!({
                "hit": {"target": "file", "size": 64}, "matched_by": ["content"],
                "range": {"start": start, "end": start + 4}, "line": 1, "unit": unit
            }))
        };
        let impl_block = declaration("Task", facade, 23, 54);
        let task_struct = declaration("Task", task, 0, 16);
        let other = declaration("Other", task, 17, 35);
        let matched = |unit: &str, start: u64, declaration: &SearchHit| {
            rift_cloud_client::PackagePatternMatch {
                package: rift_protocol::read::PackageIdentity {
                    manager: "cargo".to_owned(),
                    registry: "crates.io".to_owned(),
                    name: "demo".to_owned(),
                    version: "1.0.0".to_owned(),
                },
                file: file(unit, start),
                declaration: Some(declaration.clone()),
            }
        };
        let params: SearchParams = serde_json::from_value(
            json!({"pattern": "Task|Other", "scope": "global", "target": "symbol"}),
        )
        .expect("search request");
        let local = SearchResult {
            view: None,
            revision: None,
            results: Vec::new(),
            pagination: Pagination::new(1, 10, 0),
            warnings: Vec::new(),
        };
        let remote = super::GlobalPatternMatches {
            publication: None,
            matches: vec![
                matched(facade, 28, &impl_block),
                matched(facade, 40, &impl_block),
                matched(task, 11, &task_struct),
                matched(task, 24, &other),
                matched(task, 30, &other),
            ],
            warnings: Vec::new(),
        };
        let limit = rift_server::search_page_limit(&params).expect("an accepted limit");
        let merged = super::merge_patterns(&params, limit, local, remote);
        assert_eq!(merged.results, [impl_block, task_struct, other]);
    }

    /// A source unit names neither a package's version nor its registry, so a file two
    /// versions share, or one package name two registries serve, has one unit and the same
    /// declaration ranges in each. Each package still answers its own declaration hit, as
    /// it answers its own file hits.
    #[test]
    fn merged_patterns_answer_a_shared_file_once_per_package_version_and_registry() {
        use rift_protocol::read::{
            PackageIdentity, Pagination, SearchHit, SearchParams, SearchResult,
        };
        use serde_json::json;

        let unit = "rift://source/cargo/demo/~/src/lib.rs";
        let package = |registry: &str, version: &str| PackageIdentity {
            manager: "cargo".to_owned(),
            registry: registry.to_owned(),
            name: "demo".to_owned(),
            version: version.to_owned(),
        };
        let hit = |value: serde_json::Value| -> SearchHit {
            serde_json::from_value(value).expect("search hit fixture")
        };
        let declaration = |package: &PackageIdentity| {
            hit(json!({
                "hit": {"target": "symbol", "symbol": {
                    "fqdn": "rift://symbol/cargo/demo/~/rust/demo#Task",
                    "language": "rust", "name": "Task", "kind": "struct",
                    "origin": {"location": "dependency", "package": package, "source_kind": "authored"}
                }},
                "matched_by": ["content"], "range": {"start": 0, "end": 16}, "line": 1,
                "unit": unit
            }))
        };
        let matched = |package: PackageIdentity| rift_cloud_client::PackagePatternMatch {
            file: hit(json!({
                "hit": {"target": "file", "size": 16}, "matched_by": ["content"],
                "range": {"start": 11, "end": 15}, "line": 1, "unit": unit
            })),
            declaration: Some(declaration(&package)),
            package,
        };
        let packages = [
            package("crates.io", "1.0.0"),
            package("crates.io", "1.0.0"),
            package("crates.io", "2.0.0"),
            package("mirror.example", "1.0.0"),
        ];
        let params: SearchParams = serde_json::from_value(
            json!({"pattern": "Task", "scope": "global", "target": "symbol"}),
        )
        .expect("search request");
        let local = SearchResult {
            view: None,
            revision: None,
            results: Vec::new(),
            pagination: Pagination::new(1, 10, 0),
            warnings: Vec::new(),
        };
        let remote = super::GlobalPatternMatches {
            publication: None,
            matches: packages.iter().cloned().map(matched).collect(),
            warnings: Vec::new(),
        };
        let limit = rift_server::search_page_limit(&params).expect("an accepted limit");
        let merged = super::merge_patterns(&params, limit, local, remote);
        assert_eq!(
            merged.results,
            [
                declaration(&packages[0]),
                declaration(&packages[2]),
                declaration(&packages[3]),
            ]
        );
    }

    /// The package warnings stop at `DEPENDENCY_WARNINGS_MAX`; the global warning rides
    /// beside them and is never the one cut.
    #[test]
    fn route_warnings_stop_at_the_dependency_warnings_bound() {
        let bound = rift_protocol::read::DEPENDENCY_WARNINGS_MAX;
        let context = context_with_path_dependencies(bound + 2);
        let answered =
            GlobalRoute::unanswered(&context, RouteState::Available, Arc::new(Mutex::new(None)));
        let refused = GlobalRoute::unanswered(
            &context,
            RouteState::Unavailable {
                kind: FailureKind::Api,
                class: GlobalFailureClass::Connection,
            },
            Arc::new(Mutex::new(None)),
        );

        let answered_codes = warning_codes(&answered);
        assert_eq!(answered_codes.len(), bound, "{answered_codes:?}");
        assert_eq!(answered_codes[0], "package_context_degraded");
        let refused_codes = warning_codes(&refused);
        assert_eq!(refused_codes.len(), bound + 1, "{refused_codes:?}");
        assert_eq!(refused_codes[0], "global_api_unavailable");
        assert_eq!(refused_codes[1..], answered_codes[..]);
    }
}

#[cfg(test)]
mod captured_runtime_tests {
    use super::captured_source_matches;
    use rift_protocol::identity::SourceAddress;
    use rift_protocol::source_bytes::SourceRead;
    use serde_json::json;

    const UNIT: &str =
        "rift://source?namespace=stdlib&runtime=cpython&revision=3.12.3&path=builtins.pyi";
    const STUB: &str = "x = 1\ndef len(obj): ...\n";

    fn answer(unit: &str) -> SourceRead {
        serde_json::from_value(json!({
            "contents":[{"uri":format!("{UNIT}#0-23"),"mimeType":"text/plain","text":STUB}],
            "syntax":[
                {"index":0,"unit":unit,"language":"python","kind":"function_definition","kinds":["declaration"],"range":{"start":6,"end":22}},
                {"index":1,"parent":0,"unit":unit,"language":"python","kind":"identifier","range":{"start":10,"end":13}}
            ]
        })).expect("source answer")
    }

    #[test]
    fn runtime_stub_sources_require_exact_bytes_and_unit() {
        let uri = SourceAddress::parse(&format!("{UNIT}#0-23")).expect("runtime source");
        let matching = answer(UNIT);
        assert!(captured_source_matches(&matching, &uri, STUB));
        assert!(!captured_source_matches(
            &matching,
            &uri,
            "x = 1\ndef len(arg): ...\n"
        ));
        assert!(!captured_source_matches(&matching, &uri, "short"));
        let other_unit =
            answer("rift://source?namespace=stdlib&runtime=cpython&revision=3.12.3&path=other.pyi");
        assert!(!captured_source_matches(&other_unit, &uri, STUB));
        let shifted = SourceAddress::parse(&format!("{UNIT}#5-23")).expect("shifted range");
        assert!(!captured_source_matches(&matching, &shifted, STUB));
        let unnamed = SourceAddress::parse(
            "rift://source?namespace=stdlib&runtime=cpython&revision=3.12.3&key=other",
        )
        .expect("fileless source");
        assert!(!captured_source_matches(&matching, &unnamed, STUB));
    }
}

/// Acquires syntax for selected bindings through one source read per file and state.
pub(crate) async fn source_syntax_page(
    client: &GlobalClient,
    selected: &rift_protocol::symbol_read::ExactSymbolResult,
    publication: &mut rift_protocol::context::PublicationAgreement,
) -> Result<rift_protocol::read::SymbolSyntaxPage, RiftError> {
    use rift_protocol::source_bytes::{
        ReadSourceParams, ReadSourceResult, SourceContent, SourceInclude, selected_source_address,
    };
    use rift_protocol::symbol_read::ExactSymbolResult;
    let ExactSymbolResult::Found {
        symbol,
        revision,
        declarations,
        pagination,
        warnings,
        ..
    } = selected
    else {
        return errors::server::read_unavailable()
            .operation("sources")
            .detail("symbol sources are unavailable")
            .fail();
    };
    let id = symbol.fqdn.as_ref().ok_or_else(|| {
        errors::server::read_unavailable()
            .operation("sources")
            .detail("the selected symbol has no identity")
            .error()
    })?;
    let origin = symbol
        .registry
        .clone()
        .map(rift_protocol::identity::ReleaseOrigin::from);
    let mut files: std::collections::BTreeMap<
        String,
        (
            rift_protocol::identity::SourceAddress,
            Vec<rift_protocol::read::SourceUnitSpan>,
        ),
    > = std::collections::BTreeMap::new();
    for binding in declarations {
        let Some(span) = binding.span() else { continue };
        let uri = selected_source_address(&span, revision, origin.as_ref())?;
        let (_, spans) = files
            .entry(uri.without_range().to_string())
            .or_insert_with(|| (uri.without_range(), Vec::new()));
        spans.push(span);
    }
    let mut result = Vec::new();
    let mut remaining = rift_protocol::read::SOURCE_READ_BYTES_MAX;
    let warnings = warnings.clone();
    for (file, spans) in files.values() {
        let Some(first) = spans.first() else { continue };
        let range = spans.iter().fold(first.range.clone(), |mut range, span| {
            range.start = range.start.min(span.range.start);
            range.end = range.end.max(span.range.end);
            range
        });
        let mut request = ReadSourceParams::bytes(file.with_range(range.clone())?);
        request.include.insert(SourceInclude::Syntax);
        let answer = client.read_source_with_evidence(&request).await?;
        publication
            .observe(&answer.evidence)
            .map_err(publication_failure)?;
        let ReadSourceResult::Read(read) = answer.value else {
            return Err(source_syntax_unavailable());
        };
        let [SourceContent::Text { text, .. }] = read.contents.as_slice() else {
            return Err(source_syntax_unavailable());
        };
        let elements = read.syntax.as_ref().ok_or_else(source_syntax_unavailable)?;
        for span in spans {
            result.push(selected_source_syntax(
                span,
                elements,
                &range,
                text,
                &mut remaining,
            )?);
        }
    }

    Ok(rift_protocol::read::SymbolSyntaxPage {
        fqdn: id.clone(),
        revision: revision.clone(),
        declarations: result,
        pagination: pagination.clone(),
        origin,
        warnings,
    })
}

fn source_syntax_unavailable() -> RiftError {
    errors::server::search_coverage_unavailable()
        .operation("source syntax")
        .error()
}

fn selected_source_syntax(
    span: &rift_protocol::read::SourceUnitSpan,
    elements: &[rift_protocol::source_bytes::SourceSyntaxElement],
    range: &rift_protocol::read::TextRange,
    text: &str,
    remaining: &mut u64,
) -> Result<rift_protocol::contributions_read::ContributionDeclaration, RiftError> {
    let held = elements
        .iter()
        .filter(|element| {
            element
                .contribution
                .as_ref()
                .is_some_and(|source| source.range() == Some(&span.range))
        })
        .collect::<Vec<_>>();
    let root = held
        .first()
        .filter(|root| root.range == span.range)
        .ok_or_else(source_syntax_unavailable)?;
    let mut syntax = Vec::new();
    let mut indexes = std::collections::BTreeMap::new();
    for (index, element) in held.iter().enumerate() {
        let start = element
            .range
            .start
            .checked_sub(range.start)
            .and_then(|offset| usize::try_from(offset).ok());
        let end = element
            .range
            .end
            .checked_sub(range.start)
            .and_then(|offset| usize::try_from(offset).ok());
        let Some(source) = start.zip(end).and_then(|(start, end)| text.get(start..end)) else {
            return Err(source_syntax_unavailable());
        };
        let Some(left) = remaining.checked_sub(source.len() as u64) else {
            return errors::server::read_unavailable()
                .operation("sources")
                .detail("syntax exceeds the source byte bound")
                .fail();
        };
        *remaining = left;
        let parent = element
            .parent
            .and_then(|parent| indexes.get(&parent).copied());
        indexes.insert(element.index, index as u64);
        syntax.push(rift_protocol::read::SyntaxElement {
            contribution: Some(span.clone()),
            index: index as u64,
            unit: span.unit.clone(),
            language: element.language.clone(),
            kind: element.kind.clone(),
            kinds: element.kinds.clone(),
            range: element.range.clone(),
            source: source.to_owned(),
            regions: Vec::new(),
            parent,
            extensions: rift_protocol::read::Extensions::default(),
        });
    }
    let start = usize::try_from(span.range.start - range.start).map_err(|_| {
        errors::server::read_unavailable()
            .operation("sources")
            .detail("source range exceeds platform bounds")
            .error()
    })?;
    let end = usize::try_from(span.range.end - range.start).map_err(|_| {
        errors::server::read_unavailable()
            .operation("sources")
            .detail("source range exceeds platform bounds")
            .error()
    })?;
    let source = text.get(start..end).ok_or_else(|| {
        errors::server::read_unavailable()
            .operation("sources")
            .detail("source bytes do not cover the selected binding")
            .error()
    })?;
    Ok(rift_protocol::contributions_read::ContributionDeclaration {
        span: span.clone(),
        kind: root.kind.clone(),
        source: rift_protocol::read::SourceExcerpt {
            span: span.clone(),
            text: source.to_owned(),
        },
        regions: Vec::new(),
        syntax,
    })
}

#[cfg(test)]
mod source_syntax_tests {
    use super::selected_source_syntax;
    use rift_protocol::identity::SourceAddress;
    use rift_protocol::read::{ExactKind, Language, SourceUnitId, SourceUnitSpan, TextRange};
    use rift_protocol::source_bytes::SourceSyntaxElement;

    #[test]
    fn source_metadata_matches_local_placement_for_nested_and_equal_range_nodes()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
        use rift_protocol::configuration::HistoryConfiguration;
        use rift_protocol::dependencies::{DependenciesConfiguration, DependencyResolution};
        use rift_protocol::source_bytes::{ReadSourceParams, ReadSourceResult, SourceInclude};
        for (text, names) in [
            (
                "pub mod lamp { pub fn light() -> u8 { 1 + 2 } }\n",
                vec!["lamp", "light"],
            ),
            ("pub fn beacon() {}", vec!["beacon"]),
        ] {
            let root = tempfile::tempdir()?;
            std::fs::write(
                root.path().join("Cargo.toml"),
                "[package]\nname='probe'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
            )?;
            std::fs::write(root.path().join("lib.rs"), text)?;
            let reads = rift_server::ReadService::build_with_languages(
                root.path(),
                rift_index::WorkspaceIndexLimits::default(),
                &SourceVisibility::default(),
                &TextFileInclusion::default(),
                &LanguageFileSelections::default(),
                HistoryConfiguration::default(),
                DependenciesConfiguration {
                    resolution: DependencyResolution::Static,
                    ..DependenciesConfiguration::default()
                },
            )?;
            let mut request = ReadSourceParams::bytes(SourceAddress::parse(
                "rift://source?namespace=local&path=lib.rs",
            )?);
            request.include.insert(SourceInclude::Syntax);
            let policy = reads.source_policy().ok_or("source policy")?;
            let cache = rift_index::WorkspaceContentCache::default();
            let ReadSourceResult::Read(read) = reads.read_source(&request, policy, &cache)? else {
                panic!("source bytes")
            };
            let elements = read.syntax.expect("established syntax");
            for name in names {
                let selected = reads
                    .lookup_symbol(&serde_json::from_value(serde_json::json!({"name":name}))?)?;
                let id = selected
                    .hits
                    .iter()
                    .find(|hit| hit.symbol.name == name)
                    .and_then(|hit| hit.symbol.fqdn.clone())
                    .ok_or("established fixture identity")?;
                let local =
                    reads.symbol_syntax(&rift_protocol::read::SymbolSyntaxParams::of(id))?;
                for declaration in &local.declarations {
                    let remote = selected_source_syntax(
                        &declaration.span,
                        &elements,
                        &TextRange {
                            start: 0,
                            end: text.len() as u64,
                        },
                        text,
                        &mut { rift_protocol::read::SOURCE_READ_BYTES_MAX },
                    )?;
                    assert_eq!(
                        &remote, declaration,
                        "same placement, indexes, parents and bytes for {name}"
                    );
                    if name == "lamp" {
                        assert!(
                            !remote
                                .syntax
                                .iter()
                                .any(|element| element.kind.0 == "function_item")
                        );
                    }
                }
                if name == "beacon" {
                    assert!(
                        elements
                            .iter()
                            .enumerate()
                            .any(|(index, left)| elements[index + 1..]
                                .iter()
                                .any(|right| left.range == right.range && left.kind != right.kind)),
                        "fixture exercises equal-range grammar nodes"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn selected_syntax_reindexes_parents_and_counts_exact_source_bytes() {
        let span = SourceUnitSpan {
            unit: SourceUnitId::project("lib.rs"),
            range: TextRange { start: 4, end: 8 },
        };
        let file = SourceAddress::parse("rift://source?namespace=local&path=lib.rs")
            .expect("source address");
        let root = SourceSyntaxElement {
            contribution: Some(file.with_range(span.range.clone()).expect("contribution")),
            unit: file,
            range: span.range.clone(),
            language: Language {
                name: "rust".to_owned(),
                dialect: None,
            },
            kind: ExactKind("function_item".to_owned()),
            kinds: Vec::new(),
            index: 12,
            parent: None,
        };
        let mut child = root.clone();
        child.range = TextRange { start: 5, end: 7 };
        child.kind = ExactKind("identifier".to_owned());
        child.index = 15;
        child.parent = Some(12);
        let elements = [root, child];
        let mut remaining = 6;
        let selected =
            selected_source_syntax(&span, &elements, &span.range, "lamp", &mut remaining)
                .expect("syntax from selected bytes");
        assert_eq!(remaining, 0);
        assert_eq!(selected.span, span);
        assert_eq!(selected.source.text, "lamp");
        assert_eq!(selected.syntax.len(), 2);
        assert_eq!(selected.syntax[0].index, 0);
        assert_eq!(selected.syntax[1].index, 1);
        assert_eq!(selected.syntax[1].parent, Some(0));
        assert_eq!(selected.syntax[1].source, "am");
        assert!(selected_source_syntax(&span, &elements, &span.range, "lamp", &mut 5).is_err());
        assert!(selected_source_syntax(&span, &elements, &span.range, "灯a", &mut 6).is_err());
        assert!(
            selected_source_syntax(&span, &elements[1..], &span.range, "lamp", &mut 6).is_err()
        );
        assert!(selected_source_syntax(&span, &elements, &span.range, "lam", &mut 6).is_err());
    }
}
