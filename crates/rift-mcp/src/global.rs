//! Global package routing for current-tree reads.

pub(crate) mod answers;
pub(crate) mod asks;
pub(crate) mod candidates;
pub(crate) mod unnamed;

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fmt;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use rift_cloud_client::{
    Config, DECLARATION_POSITIONS_MAX, GlobalClient, PACKAGES_MAX,
    PackageDeclarationRequestPositionEncoding, PackageIdentity as WirePackageIdentity,
    PackagePatternMatch, PackagePatternRequest, PackagePatternRequestInclude, PackageSearchRequest,
    PackageSearchRequestInclude, PackageSearchRequestPhase, PackageSearchRequestTarget, QueryTerm,
    Warning, WarningCode,
};
use rift_dependency::DependencyContext;
use rift_error::{RiftError, errors};
use rift_protocol::configuration::GlobalConfiguration;
use rift_protocol::dependencies::{PackageAvailability, REQUESTED_PACKAGES_MAX, RequestedPackage};
use rift_protocol::identity::{Registry, ReleaseOrigin};
use rift_protocol::read::{
    ExactKind, GlobalFailureClass, GlobalPageWarningCode, Pagination, ReadWarning, ResultOrder,
    SearchHit, SearchHitTarget, SearchParams, SearchParamsTarget, SearchResult, SearchScope,
    SourceUnitSpan, SymbolAddress,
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
    observation: Arc<StdMutex<Option<ServiceState>>>,
    /// Name-only targets the index answered, kept for the server's life.
    standard: StdMutex<answers::StandardAnswers>,
    /// Requests for those targets that go on after the answer they began in.
    asks: StdMutex<asks::RunningAsks>,
}

impl Default for GlobalState {
    fn default() -> Self {
        Self {
            telemetry: rift_cloud_client::telemetry::Policy::of_process(std::path::Path::new(".")),
            client: Mutex::default(),
            observation: Arc::default(),
            standard: StdMutex::default(),
            asks: StdMutex::default(),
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
    /// Counts the clients this server built; a replaced client has a greater number.
    generation: u64,
    config: Config,
    credential: Option<OsString>,
    client: GlobalClient,
}

/// Importer-selected dependencies carried by one current-tree read.
#[derive(Debug)]
pub(crate) struct ReadContext {
    /// The context under the compiled entry bound, as `ReadService::read_context` answered it.
    context: Arc<DependencyContext>,
    release: Option<rift_protocol::revision::Revision>,
}

impl ReadContext {
    /// The context a read of `reads` sends for `requested` under `scope` and `revision`.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] naming `packages` where `ReadService::read_context` refuses
    /// the argument.
    pub(crate) fn accepted(
        reads: &ReadService,
        scope: &SearchScope,
        revision: Option<&rift_protocol::revision::Revision>,
        requested: &[RequestedPackage],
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
            release: revision
                .filter(|r| *scope == SearchScope::Global && r.release_version().is_some())
                .cloned(),
        })
    }

    /// Restrict a package service to the release requested in its chosen checkout.
    fn selection(
        &self,
        configuration: &GlobalConfiguration,
    ) -> Result<rift_cloud_client::ReadContext, RiftError> {
        let mut selected = importer_context(&self.context, &configuration.registries)?;
        if let Some(revision) = &self.release
            && let rift_protocol::revision::RevisionPoint::Release(
                rift_protocol::identity::SymbolNamespace::Package { manager, name, .. },
                version,
            ) = revision.point()
        {
            selected.packages.retain(|entry| {
                entry.manager == *manager
                    && entry.name == *name
                    && entry.version.as_deref() == Some(version)
            });
            selected.runtimes.clear();
            selected.repositories.clear();
        }
        Ok(selected)
    }

    /// The context a read of `reads` requesting no package sends: the snapshot's own.
    pub(crate) fn snapshot(reads: &ReadService) -> Self {
        Self {
            context: Arc::clone(reads.dependency_context()),
            release: None,
        }
    }
}

/// Importer-selected owners, service state and advertised features for one read.
///
/// A read whose route answers no client carries project hits alone, with the typed
/// global warning naming why.
pub(crate) struct GlobalRoute {
    pub(crate) client: Option<GlobalClient>,
    pub(crate) remote_packages: Vec<WirePackageIdentity>,
    context: Arc<DependencyContext>,
    pub(crate) has_remote_owners: bool,
    pub(crate) state: RouteState,
    unadvertised_feature: Option<String>,
    observation: Arc<StdMutex<Option<ServiceState>>>,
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
    /// bound its capabilities advertise. A global API that does not answer by `deadline`
    /// leaves the route unavailable.
    pub(crate) async fn route(
        &self,
        configuration: &GlobalConfiguration,
        read: &ReadContext,
        deadline: tokio::time::Instant,
    ) -> GlobalRoute {
        let route = self.route_inner(configuration, read, deadline).await;
        route.record_observation();
        route
    }

    /// Records the state of the global index that a request met; one line is logged when
    /// it differs from the state the last request met.
    pub(crate) fn observe(&self, state: RouteState) {
        observe_state(&self.observation, state);
    }

    /// Runs `f` on the accepted standard library answers of this server.
    pub(crate) fn with_standard_answers<R>(
        &self,
        f: impl FnOnce(&mut answers::StandardAnswers) -> R,
    ) -> R {
        let mut held = match self.standard.lock() {
            Ok(held) => held,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut held)
    }

    /// Runs `f` on the requests for library names that go on.
    pub(crate) fn with_running_asks<R>(&self, f: impl FnOnce(&mut asks::RunningAsks) -> R) -> R {
        f(&mut self.asks.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Keeps the accepted answers for the server's life, and that the index gave none for the
    /// other addresses of `asked`, until `failure_ttl` passes.
    pub(crate) fn remember_standard_answers(
        &self,
        generation: u64,
        (release, registry): &(rift_protocol::revision::Revision, Option<Registry>),
        asked: &std::collections::BTreeSet<SymbolAddress>,
        accepted: &[answers::StandardTarget],
        failure_ttl: std::time::Duration,
    ) {
        self.with_standard_answers(|answers| {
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
                    answers.miss(
                        generation,
                        (address.clone(), release.clone(), registry.clone()),
                        now,
                        failure_ttl,
                    );
                }
            }
        });
    }

    /// Routes exact callee source owners through the configured global client.
    /// Callees select their importer-established package and runtime versions. A global API
    /// that does not answer by `deadline` leaves the route unavailable.
    pub(crate) async fn callee_route(
        &self,
        configuration: &GlobalConfiguration,
        read: &ReadContext,
        callees: &[PackageCallee],
        deadline: tokio::time::Instant,
    ) -> GlobalRoute {
        let route = self
            .callee_route_inner(configuration, read, callees, deadline)
            .await;
        route.record_observation();
        route
    }

    async fn callee_route_inner(
        &self,
        configuration: &GlobalConfiguration,
        read: &ReadContext,
        callees: &[PackageCallee],
        deadline: tokio::time::Instant,
    ) -> GlobalRoute {
        let context = &read.context;
        let unanswered =
            |state| GlobalRoute::unanswered(context, state, Arc::clone(&self.observation));
        if !configuration.enabled {
            return unanswered(RouteState::Disabled);
        }
        let callees = served_callees(callees, &configuration.registries);
        if !callees.iter().any(|callee| callee_origin(callee).is_some()) {
            return unanswered(RouteState::Available);
        }
        let client = match self.client(configuration).await {
            Ok(client) => client,
            Err(error) => return unanswered(failure_state(&error)),
        };
        match served_callee_client(&client, context, &configuration.registries, &callees) {
            Ok(client) => {
                let capabilities = client.capabilities();
                if let Err(error) = client.answer_by(deadline, "getStats", capabilities).await {
                    return unanswered(failure_state(&error));
                }
                let mut route = unanswered(RouteState::Available);
                route.client = Some(client);
                route.has_remote_owners = true;
                route
            }
            Err(error) => unanswered(failure_state(&error)),
        }
    }

    /// Selects importer owners locally and learns read bounds from catalog statistics.
    async fn route_inner(
        &self,
        configuration: &GlobalConfiguration,
        read: &ReadContext,
        deadline: tokio::time::Instant,
    ) -> GlobalRoute {
        let unanswered = |context: &Arc<DependencyContext>, state| {
            GlobalRoute::unanswered(context, state, Arc::clone(&self.observation))
        };
        if !configuration.enabled {
            return unanswered(&read.context, RouteState::Disabled);
        }
        if read.context.degradations().iter().any(|degradation| {
            matches!(degradation.resolver, rift_dependency::Degraded::Manager(_))
        }) {
            rift_tracing::warn!(
                component = "global",
                operation = "read_context",
                "importer selection exceeds the context bound"
            );
            return unanswered(
                &read.context,
                RouteState::Unavailable {
                    kind: FailureKind::Response,
                    class: GlobalFailureClass::InvalidResponse,
                },
            );
        }
        if read.context.entries().is_empty() {
            return unanswered(&read.context, RouteState::Available);
        }
        let client = match self.client(configuration).await {
            Ok(client) => client,
            Err(error) => return unanswered(&read.context, failure_state(&error)),
        };
        let entries_max = client.dependency_entries_max();
        let entries_max = match client.answer_by(deadline, "getStats", entries_max).await {
            Ok(maximum) => maximum,
            Err(error) => return unanswered(&read.context, failure_state(&error)),
        };
        if read.context.entries().len() > entries_max {
            rift_tracing::warn!(
                component = "global",
                operation = "read_context",
                "importer selection exceeds the advertised context bound"
            );
            return unanswered(
                &read.context,
                RouteState::Unavailable {
                    kind: FailureKind::Response,
                    class: GlobalFailureClass::InvalidResponse,
                },
            );
        }
        let selection = match read.selection(configuration) {
            Ok(selection) => selection,
            Err(error) => return unanswered(&read.context, failure_state(&error)),
        };
        let has_remote_owners = !selection.packages.is_empty()
            || !selection.runtimes.is_empty()
            || !selection.repositories.is_empty();
        let remote_packages = selection
            .packages
            .iter()
            .filter_map(|package| {
                Some(WirePackageIdentity {
                    manager: package.manager.clone(),
                    registry: package.registry.to_string(),
                    name: package.name.clone(),
                    version: package.version.as_ref()?.clone(),
                })
            })
            .collect();
        match client.with_read_context(selection) {
            Ok(client) => {
                let mut route = unanswered(&read.context, RouteState::Available);
                route.client = Some(client);
                route.remote_packages = remote_packages;
                route.has_remote_owners = has_remote_owners;
                route
            }
            Err(error) => unanswered(&read.context, failure_state(&error)),
        }
    }

    pub(crate) async fn client(
        &self,
        configuration: &GlobalConfiguration,
    ) -> Result<GlobalClient, RiftError> {
        self.client_generation(configuration)
            .await
            .map(|(client, _)| client)
    }

    /// The client with the generation that tags the answers asked through it.
    pub(crate) async fn client_generation(
        &self,
        configuration: &GlobalConfiguration,
    ) -> Result<(GlobalClient, u64), RiftError> {
        let mut config = Config::try_from(configuration)?;
        config.telemetry = self.telemetry.clone();
        let credential = std::env::var_os(&config.token_env);
        let mut held = self.client.lock().await;
        if let Some(slot) = held.as_ref()
            && slot.config == config
            && slot.credential == credential
        {
            return Ok((slot.client.clone(), slot.generation));
        }
        let client = GlobalClient::new(config.clone())?;
        let generation = held.as_ref().map_or(1, |slot| slot.generation + 1);
        // Answers of the replaced endpoint or credential are not the new index's answers.
        self.with_standard_answers(|answers| answers.begin(generation));
        self.with_running_asks(|asks| *asks = asks::RunningAsks::default());
        *held = Some(ClientSlot {
            generation,
            config,
            credential,
            client: client.clone(),
        });
        Ok((client, generation))
    }
}

/// Asks the global API which declaration holds each callee's position, one request per
/// position encoding the walk's engines counted in.
///
/// A callee in an installed package is asked at the exact version its install folder
/// names, since a position belongs to one version of a file. A runtime callee is asked
/// only when its source root establishes an exact runtime version. Unversioned standard
/// library positions remain unasked. Each position is answered at the release it names.
///
/// # Errors
///
/// Returns [`RiftError`] when a request fails; nothing the earlier requests named is
/// kept.
pub(crate) async fn callee_declarations(
    client: &GlobalClient,
    registries: &rift_protocol::configuration::RegistryConfiguration,
    callees: &[PackageCallee],
) -> Result<CalleeDeclarations, RiftError> {
    use rift_protocol::source_read::DeclarationPositionResult;
    let callees = served_callees(callees, registries);
    let mut named = HashMap::new();
    let mut verified = HashMap::new();
    let mut publication = rift_protocol::context::PublicationAgreement::default();
    for request in declaration_requests(&callees) {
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
                return Err(
                    rift_protocol::symbol_read::SymbolUnavailableReason::NoResultsFound.read_error(
                        "declaration position",
                        &rift_protocol::symbol_read::SymbolReadErrorContext::new(
                            "a target binding for the declaration",
                        ),
                    ),
                );
            }
            let (Some(selected), Some(target)) = (
                released_source_lookup(&position.unit),
                released_source_lookup(&target_source),
            ) else {
                continue;
            };
            if !runtime_callee_selected(&callees, &selected, &target)
                || !captured_callee_source(
                    client,
                    &callees,
                    &selected,
                    &target_source,
                    &mut verified,
                    &mut publication,
                )
                .await?
            {
                continue;
            }
            let key = CalleePosition {
                unit: position.unit.clone(),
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
    let SourceTarget::Path(_) = uri.target() else {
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
    let unit = uri.without_range();
    Some(ReleasedSourceLookup {
        owner,
        revision,
        origin,
        span: rift_protocol::read::SourceUnitSpan {
            unit,
            range: uri
                .range()
                .cloned()
                .unwrap_or(rift_protocol::read::TextRange { start: 0, end: 0 }),
        },
    })
}

/// Whether the declaration the global API named for a runtime callee lies in the runtime
/// release and file the callee was found in. A runtime release and path identify immutable
/// stub bytes, so the selected address decides membership; callees outside a runtime pass.
fn runtime_callee_selected(
    callees: &[PackageCallee],
    selected: &ReleasedSourceLookup,
    target: &ReleasedSourceLookup,
) -> bool {
    for callee in callees {
        let Some((origin, release)) = callee_release(callee) else {
            continue;
        };
        let Ok(unit) = rift_core::SourceUnitId::for_origin(&origin, callee.path()) else {
            continue;
        };
        let address = unit.address();
        if address.target() != selected.span.unit.target()
            || address.namespace() != selected.span.unit.namespace()
            || address.selector("package") != selected.span.unit.selector("package")
            || address.selector("runtime") != selected.span.unit.selector("runtime")
        {
            continue;
        }
        let CalleePackage::Runtime(runtime) = callee.package() else {
            return true;
        };
        return selected.revision == release
            && runtime.namespace().is_ok_and(|owner| owner == target.owner);
    }
    true
}

async fn captured_callee_source(
    client: &GlobalClient,
    callees: &[PackageCallee],
    selected: &ReleasedSourceLookup,
    target: &rift_protocol::identity::SourceAddress,
    verified: &mut HashMap<rift_protocol::identity::SourceAddress, bool>,
    publication: &mut rift_protocol::context::PublicationAgreement,
) -> Result<bool, RiftError> {
    use rift_protocol::source_bytes::{ReadSourceParams, ReadSourceResult, SourceInclude};
    let Some(held) = callees.iter().find_map(|callee| {
        let position = callee_position(callee, &callee_origin(callee)?)?;
        (position.unit == selected.span.unit)
            .then(|| callee.captured_source())
            .flatten()
    }) else {
        return Ok(true);
    };
    if let Some(matched) = verified.get(target) {
        return Ok(*matched);
    }
    let mut request = ReadSourceParams::bytes(target.clone());
    request.include.insert(SourceInclude::Syntax);
    let answer = client.read_source_with_evidence(&request).await?;
    publication
        .observe(&answer.evidence)
        .map_err(publication_failure)?;
    let matched = match answer.value {
        ReadSourceResult::Read(read) => captured_source_matches(&read, target, held),
        ReadSourceResult::Unavailable(_) => false,
    };
    verified.insert(target.clone(), matched);
    Ok(matched)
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
    let captured = uri.range().and_then(|range| {
        held.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
    });
    if returned != uri || captured != Some(text.as_str()) {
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

/// The requests asking for `callees`' positions: consecutive requests per position
/// encoding, each within the positions one request carries, every position once.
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

/// `positions` batched by encoding, each position once, in the order met. A request holds
/// at most [`DECLARATION_POSITIONS_MAX`] positions; the next position of a full request's
/// encoding opens another request.
fn batched_positions(
    positions: impl IntoIterator<Item = (PackageDeclarationRequestPositionEncoding, CalleePosition)>,
) -> Vec<rift_protocol::source_read::FindDeclarationsParams> {
    use rift_protocol::source_read::{
        FindDeclarationsParams, PositionEncoding as Encoding, SourcePosition,
    };
    let mut requests: Vec<FindDeclarationsParams> = Vec::new();
    let mut asked = HashSet::new();
    for (position_encoding, key) in positions {
        let encoding = match position_encoding {
            PackageDeclarationRequestPositionEncoding::Utf8 => Encoding::Utf8,
            PackageDeclarationRequestPositionEncoding::Utf16 => Encoding::Utf16,
        };
        if !asked.insert((position_encoding, key.clone())) {
            continue;
        }
        let open = requests.iter().position(|request| {
            request.position_encoding == encoding
                && request.positions.len() < DECLARATION_POSITIONS_MAX
        });
        let index = open.unwrap_or_else(|| {
            requests.push(FindDeclarationsParams {
                position_encoding: encoding,
                positions: Vec::new(),
            });
            requests.len() - 1
        });
        let request = &mut requests[index];
        request.positions.push(SourcePosition {
            unit: key.unit,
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
    if callee.needs_installed_position() {
        return None;
    }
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
        unit: rift_protocol::source_bytes::selected_source_address(
            &SourceUnitSpan {
                unit: unit.address(),
                range: rift_protocol::read::TextRange { start: 0, end: 0 },
            },
            &revision,
            release_origin.as_ref(),
        )
        .ok()?
        .without_range(),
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
    let precise = precise_page.items;
    let broad = if query.has_broad_phase() {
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
        broad_page.items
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
    reason.reason().read_error(
        "publication agreement",
        &rift_protocol::symbol_read::SymbolReadErrorContext::new(
            "the selected package publication",
        ),
    )
}

/// Package search candidates grouped by ranking phase.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct GlobalSearchCandidates {
    pub(crate) precise: Vec<SearchHit>,
    pub(crate) broad: Vec<SearchHit>,
    pub(crate) warnings: Vec<ReadWarning>,
}

/// A pattern can also return declarations. Only its file hits count as matches.
pub(crate) fn file_matches(hits: &[SearchHit]) -> u64 {
    hits.iter()
        .filter(|hit| matches!(hit.hit, SearchHitTarget::File { .. }))
        .count() as u64
}

#[derive(Default)]
struct PatternCollector {
    matches: Vec<PackagePatternMatch>,
    declared:
        std::collections::BTreeSet<(rift_protocol::read::PackageIdentity, PatternDeclaration)>,
    local_matches: u64,
    bounds: rift_server::PatternBounds,
}

impl PatternCollector {
    fn push(
        &mut self,
        params: &SearchParams,
        mut matched: PackagePatternMatch,
    ) -> Result<(), RiftError> {
        if params.target == SearchParamsTarget::File
            || matched
                .declaration
                .as_ref()
                .and_then(PatternDeclaration::of)
                .is_some_and(|key| !self.declared.insert((matched.package.clone(), key)))
        {
            matched.declaration = None;
        }
        if params.target == SearchParamsTarget::Symbol {
            if matched.declaration.is_none() {
                return Ok(());
            }
            matched.file.source = None;
        }
        self.bounds.check_matches(
            self.local_matches
                .saturating_add(self.matches.len() as u64 + 1),
        )?;
        self.matches.push(matched);
        Ok(())
    }

    /// Keep a bounded cache of text until the final order is known. A cache miss
    /// only needs another read if the hit is on the requested page.
    fn cache_source(&mut self, index: usize) -> bool {
        let matched = &mut self.matches[index];
        let bytes = matched.file.source.as_ref().map_or(0, String::len)
            + matched
                .declaration
                .as_ref()
                .and_then(|hit| hit.source.as_ref())
                .map_or(0, String::len);
        if self.bounds.retain_source(bytes).is_ok() {
            return true;
        }
        matched.file.source = None;
        if let Some(hit) = &mut matched.declaration {
            hit.source = None;
        }
        false
    }

    fn selected(
        &self,
        params: &SearchParams,
        local: &[SearchHit],
        limit: usize,
    ) -> Vec<(usize, bool)> {
        let mut hits = local.iter().map(|hit| (hit, None)).collect::<Vec<_>>();
        for (index, matched) in self.matches.iter().enumerate() {
            if let Some(hit) = &matched.declaration {
                hits.push((hit, Some((index, true))));
            }
            if params.target != SearchParamsTarget::Symbol {
                hits.push((&matched.file, Some((index, false))));
            }
        }
        order_by_search_hit(&mut hits, params.order, |item| item.0);
        page_window(hits, params.page, limit)
            .0
            .into_iter()
            .filter_map(|(_, key)| key)
            .collect()
    }
}

/// Read only missing text for selected rows from the same immutable view.
/// The final answer checks project and package source together.
async fn fill_pattern_source(
    client: &GlobalClient,
    request: &PackagePatternRequest,
    limit: i64,
    view: &rift_protocol::symbol_read::CapturedView,
    collector: &mut PatternCollector,
    missing: &HashMap<usize, (u64, usize)>,
    selected: Vec<(usize, bool)>,
) -> Result<(), RiftError> {
    let mut pages = std::collections::BTreeMap::new();
    for (index, declaration) in selected {
        if let Some(&(page, slot)) = missing.get(&index) {
            pages
                .entry(page)
                .or_insert_with(Vec::new)
                .push((slot, index, declaration));
        }
    }
    let mut bounds = rift_server::PatternBounds::default();
    for (number, rows) in pages {
        let mut page = client
            .search_package_patterns(request, limit, number)
            .await?;
        page.captured_view(Some(view))?;
        for (slot, index, declaration) in rows {
            let Some(item) = page.items.get_mut(slot) else {
                return errors::server::read_invalid()
                    .field("pattern")
                    .violation("the package page changed")
                    .fail();
            };
            let matched = &mut collector.matches[index];
            let source = if declaration {
                item.declaration.as_mut().and_then(|hit| hit.source.take())
            } else {
                item.source.take()
            };
            if let Some(text) = &source {
                bounds.retain_source(text.len())?;
            }
            if declaration {
                if let Some(hit) = &mut matched.declaration {
                    hit.source = source;
                }
            } else {
                matched.file.source = source;
            }
        }
    }
    Ok(())
}

/// Reads every page of package matches for an accepted `pattern` search.
/// The request uses the advertised maximum result count.
pub(crate) async fn package_patterns<Hits: Future<Output = Result<Vec<SearchHit>, RiftError>>>(
    client: &GlobalClient,
    params: &SearchParams,
    packages: &[WirePackageIdentity],
    (local_matches, page_limit, local): (u64, usize, impl FnOnce() -> Hits),
) -> Result<GlobalPatternMatches, RiftError> {
    let Some(pattern) = params.pattern.clone() else {
        return Ok(GlobalPatternMatches::default());
    };
    let mut request = PackagePatternRequest {
        context: None,
        registry: params.registry.clone(),
        revision: None,
        pattern,
        packages: Some(packages.to_vec()),
        include: includes_source(params)
            .then_some(PackagePatternRequestInclude { source: Some(true) }),
    };
    let limit =
        rift_cloud_client::PAGE_LIMIT_MAX.min(client.capabilities().await?.bounds.page_limit_max);
    let mut result = GlobalPatternMatches::default();
    let mut collector = PatternCollector {
        local_matches,
        ..PatternCollector::default()
    };
    let mut missing = HashMap::new();
    let mut view = None;
    let mut number = 1;
    loop {
        let page = client
            .search_package_patterns(&request, limit, number)
            .await?;
        view = Some(page.captured_view(view.as_ref())?);
        let publication = rift_protocol::context::PublicationEvidence::new(
            &page.analyzer_revision,
            &page.corpus_revision,
        )
        .map_err(publication_failure)?;
        if let Some(previous) = &result.publication {
            previous.accept(&publication).map_err(publication_failure)?;
        } else {
            result.publication = Some(publication);
            request.revision = Some(page.revision.clone());
        }
        if params.target != SearchParamsTarget::Symbol {
            // Each package item represents one file match, with its declaration if any.
            collector
                .bounds
                .check_matches(local_matches.saturating_add(page.pagination.total))?;
        }
        extend_page_warnings(&mut result.warnings, page.warnings);
        for (slot, mut item) in page.items.into_iter().enumerate() {
            // Move the wire text into the result without copying it. Do not retain
            // source for a target the request did not select.
            let file = item.source.take();
            let symbol = item.declaration.as_mut().and_then(|hit| hit.source.take());
            let mut matched = PackagePatternMatch::try_from(&item)?;
            matched.file.source = file;
            if let Some(hit) = &mut matched.declaration {
                hit.source = symbol;
            }
            let index = collector.matches.len();
            collector.push(params, matched)?;
            if index < collector.matches.len() && !collector.cache_source(index) {
                missing.insert(index, (number, slot));
            }
        }
        if number >= page.pagination.pages {
            if !missing.is_empty()
                && let Some(view) = &view
            {
                let selected = collector.selected(params, &local().await?, page_limit);
                fill_pattern_source(
                    client,
                    &request,
                    limit,
                    view,
                    &mut collector,
                    &missing,
                    selected,
                )
                .await?;
            }
            result.matches = collector.matches;
            return Ok(result);
        }
        number += 1;
    }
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
        let warning = ReadWarning::GlobalPageWarning {
            warning_code: match warning.code {
                WarningCode::PublicationChanged => GlobalPageWarningCode::PublicationChanged,
                WarningCode::FeatureUnavailable => GlobalPageWarningCode::FeatureUnavailable,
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
        context: None,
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
    id: SymbolAddress,
    kind: ExactKind,
    revision: rift_protocol::revision::Revision,
    origin: Option<ReleaseOrigin>,
    target_source: Option<SourceUnitSpan>,
}

/// One package position as a request carries it and its answer names it.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CalleePosition {
    unit: rift_protocol::identity::SourceAddress,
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
fn symbol_qualified_name(identity: &SymbolAddress) -> String {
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
    for hit in remote.precise {
        let identity = rift_cloud_client::search_hit_identity(&hit)?;
        precise.push(ranked_search_hit(
            identity.clone(),
            candidate_fields(&hit),
            parsed.as_ref(),
            &hit,
        ));
        payloads.entry(identity).or_insert(hit);
    }
    let mut broad = Vec::new();
    for hit in remote.broad {
        let identity = rift_cloud_client::search_hit_identity(&hit)?;
        broad.push(ranked_search_hit(
            identity.clone(),
            candidate_fields(&hit),
            parsed.as_ref(),
            &hit,
        ));
        payloads.entry(identity).or_insert(hit);
    }
    let local_input = RankingInput::new(RankingInputKind::Identifier, local_order);
    let remote_input = RankingInput::new(RankingInputKind::Lexical, precise);
    let mut ranked = fuse(
        &[local_input, remote_input],
        MERGE_WEIGHTS,
        QueryPhase::Precise,
    );
    {
        let broad_input = RankingInput::new(RankingInputKind::Lexical, broad);
        let broad_ranked = fuse(&[broad_input], MERGE_WEIGHTS, QueryPhase::Broad);
        ranked.append_phase(broad_ranked);
    }
    if !history_order.is_empty() {
        let history_input = RankingInput::new(RankingInputKind::Identifier, history_order);
        let history_ranked = fuse(&[history_input], MERGE_WEIGHTS, QueryPhase::Precise);
        ranked.append_phase(history_ranked);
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
        text_revisions: if params.scope == SearchScope::Global {
            Vec::new()
        } else {
            local.text_revisions
        },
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
    for matched in remote.matches {
        if let Some(declaration) = matched.declaration {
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
        text_revisions: if params.scope == SearchScope::Global {
            Vec::new()
        } else {
            local.text_revisions
        },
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
    unit: &rift_protocol::read::SourceAddress,
    symbol_fqdn: &SymbolAddress,
) -> Result<DocumentIdentity, RiftError> {
    let unit = rift_core::SourceUnitId::from_address(unit).map_err(|_| {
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
    order_by_search_hit(hits, order, |hit| hit);
}

/// Sorts `items` in the `order` of the search hit that `hit_of` reads from each.
fn order_by_search_hit<T>(items: &mut [T], order: ResultOrder, hit_of: impl Fn(&T) -> &SearchHit) {
    items.sort_by(|left, right| {
        let (left, right) = (hit_of(left), hit_of(right));
        // A hit only retained revisions hold follows every current hit in each order.
        let history = left
            .last_revision
            .is_some()
            .cmp(&right.last_revision.is_some());
        history.then_with(|| match order {
            ResultOrder::Relevance => std::cmp::Ordering::Equal,
            ResultOrder::Path => left
                .path
                .is_none()
                .cmp(&right.path.is_none())
                .then_with(|| left.path.cmp(&right.path))
                .then_with(|| left.unit.cmp(&right.unit))
                .then_with(|| search_hit_key(left).cmp(search_hit_key(right))),
            ResultOrder::Identity => search_hit_key(left).cmp(search_hit_key(right)),
        })
    });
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
    /// Discards a remote lane that failed after capability discovery: the read answers project
    /// hits alone, with the typed global warning naming the failure.
    ///
    /// A lane the global API does not advertise is no failure of the
    /// service: the importer-context warnings stand, and the read warns
    /// `feature_unavailable` naming the feature.
    pub(crate) fn discard_remote(&mut self, error: &RiftError) {
        self.client = None;
        self.remote_packages.clear();
        if let Some(feature) = unadvertised_feature(error) {
            self.unadvertised_feature = Some(feature.to_owned());
            return;
        }
        self.has_remote_owners = false;
        self.state = failure_state(error);
        self.record_observation();
    }

    /// The warnings a read whose `scope` reaches packages carries: the typed global
    /// warning when the global API did not answer, or `feature_unavailable` when it
    /// does not advertise the feature the read needs, then every package and
    /// dependency-context warning. Those name each degraded resolver in resolver order, then each context entry no public
    /// registry serves with the missing capability its kind names. Entry-bound omissions
    /// are logged by the route and do not become dependency-context warnings.
    pub(crate) fn warnings(&self) -> Vec<ReadWarning> {
        let degraded = self
            .context
            .degradations()
            .iter()
            .filter_map(|degradation| {
                if matches!(degradation.resolver, rift_dependency::Degraded::Manager(_)) {
                    return None;
                }
                Some(ReadWarning::PackageContextDegraded {
                    resolver: degradation.resolver.as_str().to_owned(),
                    reason: degradation.reason.clone(),
                })
            });
        let unavailable = self.context.unavailable_entries().filter_map(|entry| {
            let reason = entry.availability.unavailable_reason()?;
            Some(ReadWarning::PackageUnavailable {
                entry: entry.clone(),
                reason: reason.to_owned(),
            })
        });
        self.state_warning()
            .into_iter()
            .chain(
                self.unadvertised_feature
                    .as_deref()
                    .map(unadvertised_feature_warning),
            )
            .chain(degraded.chain(unavailable))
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

    /// A route without a remote client retains its importer context and service state.
    fn unanswered(
        context: &Arc<DependencyContext>,
        state: RouteState,
        observation: Arc<StdMutex<Option<ServiceState>>>,
    ) -> Self {
        Self {
            client: None,
            remote_packages: Vec::new(),
            context: Arc::clone(context),
            has_remote_owners: false,
            state,
            unadvertised_feature: None,
            observation,
        }
    }

    fn record_observation(&self) {
        observe_state(&self.observation, self.state);
    }
}

fn observe_state(observation: &StdMutex<Option<ServiceState>>, state: RouteState) {
    let service_state = state.service_state();
    let transitioned = {
        let mut observed = match observation.lock() {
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
        log_service_transition(state);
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

/// `slot` reading as the importer of `context`, naming only packages of the registries the
/// global index serves, so no request names a package of a private registry. Every global
/// read client is built here.
///
/// # Errors
///
/// Returns [`RiftError`] where `context` names an invalid registry or the client refuses the
/// selection.
pub(crate) fn served_client(
    slot: &rift_cloud_client::GlobalClient,
    context: &DependencyContext,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> Result<rift_cloud_client::GlobalClient, RiftError> {
    served_callee_client(slot, context, registries, &[])
}

/// A read target the global index does not serve: a package of a registry other than the one
/// the configuration names for its manager, or of a manager that names none.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct UnservedTarget;

/// Admits `owner` read at `registry` for a global request. A package is allowed only when its
/// registry is known and equals the one the configuration names for its manager; a runtime
/// is always allowed, and an owner that is not a package or runtime never reaches the global
/// index. Every remote read calls this before it builds a request.
///
/// # Errors
///
/// Returns [`UnservedTarget`] for a package of an unserved registry.
pub(crate) fn served_target<R>(
    owner: &rift_protocol::identity::SymbolNamespace<R>,
    registry: Option<&Registry>,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> Result<(), UnservedTarget> {
    match owner {
        rift_protocol::identity::SymbolNamespace::Package { manager, .. } => {
            match (registry, registries.for_manager(manager)) {
                (Some(asked), Some(served)) if asked == &served => Ok(()),
                _ => Err(UnservedTarget),
            }
        }
        _ => Ok(()),
    }
}

/// Checks every context entry of the package `owner`: it must be canonical and recorded at the
/// registry the configuration names for its manager. With an explicit registry, the entries of
/// other registries are set aside. A canonical manifest requirement names no registry, so
/// the lockfile entries of the package decide for it where there are any. Returns whether an
/// entry was checked.
///
/// # Errors
///
/// Returns [`UnservedTarget`] for an entry that is not canonical, has no valid registry or
/// sits at an unserved registry.
pub(crate) fn served_entries(
    context: &DependencyContext,
    owner: &rift_protocol::identity::SymbolAddressNamespace,
    explicit: Option<&Registry>,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> Result<bool, UnservedTarget> {
    let rift_protocol::identity::SymbolNamespace::Package { manager, name, .. } = owner else {
        return Ok(false);
    };
    let configured = registries.for_manager(manager);
    let entries = || {
        context
            .entries()
            .iter()
            .filter(|entry| &entry.manager == manager && &entry.name == name)
    };
    let locked = entries().any(|entry| entry.version.is_some());
    let mut recorded = false;
    for entry in entries() {
        let origin = entry
            .registry
            .as_deref()
            .and_then(|value| Registry::parse(value).ok());
        if origin.is_some() && explicit.is_some() && origin.as_ref() != explicit {
            continue;
        }
        let canonical =
            entry.availability == rift_protocol::dependencies::PackageAvailability::Canonical;
        if canonical && locked && entry.version.is_none() && entry.registry.is_none() {
            continue;
        }
        recorded = true;
        let served = origin.is_some() && origin == configured;
        if !served || !canonical {
            return Err(UnservedTarget);
        }
    }
    Ok(recorded)
}

/// Admits `owner` as a read target the way [`served_target`] does, resolving the registry the
/// request leaves open. The dependency context decides first: every entry of the owner must be
/// canonical and recorded at the configured registry (an explicit registry sets aside the
/// entries of other registries), and the release selection must succeed. The configured
/// registry stands in only when the context has no entry at all for the owner.
///
/// # Errors
///
/// Returns [`UnservedTarget`] for a package of an unserved registry, an entry that is not
/// canonical or has no registry, and a selection the context refuses.
pub(crate) fn served_release(
    context: &DependencyContext,
    owner: &rift_protocol::identity::SymbolAddressNamespace,
    explicit: Option<&Registry>,
    revision: Option<&rift_protocol::revision::Revision>,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> Result<(), UnservedTarget> {
    let rift_protocol::identity::SymbolNamespace::Package { manager, .. } = owner else {
        return Ok(());
    };
    let configured = registries.for_manager(manager);
    let recorded = served_entries(context, owner, explicit, registries)?;
    let selected = context
        .select_release_origin(owner, explicit, revision)
        .map_err(|_| UnservedTarget)?;
    let registry = match selected {
        Some((_, Some(origin))) => Some(origin),
        _ if recorded => configured.clone(),
        _ => explicit.cloned().or(configured),
    };
    served_target(owner, registry.as_ref(), registries)
}

/// Whether the global index may be asked about `callee`: an installed package is served
/// only from the registry the configuration names for its manager.
fn callee_served(
    callee: &PackageCallee,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> bool {
    match callee.package() {
        CalleePackage::Installed(package) => Registry::parse(&package.registry)
            .is_ok_and(|registry| registries.for_manager(&package.manager) == Some(registry)),
        CalleePackage::Runtime(_) | CalleePackage::StandardLibrary(_) => true,
    }
}

/// The callees the global index may be asked about.
fn served_callees(
    callees: &[PackageCallee],
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> Vec<PackageCallee> {
    callees
        .iter()
        .filter(|callee| callee_served(callee, registries))
        .cloned()
        .collect()
}

/// `slot` reading the importer owners of `context` and the installed owners of `callees`
/// that `registries` serve; the one constructor of a global read client.
///
/// # Errors
///
/// Returns [`RiftError`] where a registry is invalid or the client refuses the selection.
pub(crate) fn served_callee_client(
    slot: &rift_cloud_client::GlobalClient,
    context: &DependencyContext,
    registries: &rift_protocol::configuration::RegistryConfiguration,
    callees: &[PackageCallee],
) -> Result<rift_cloud_client::GlobalClient, RiftError> {
    let mut selection = importer_context(context, registries)?;
    for callee in callees
        .iter()
        .filter(|callee| callee_served(callee, registries))
    {
        match callee.package() {
            CalleePackage::Installed(package) => {
                let registry = Registry::parse(&package.registry).map_err(|_| {
                    errors::server::read_invalid()
                        .field("context")
                        .violation("invalid importer owner or version")
                        .error()
                })?;
                let package = rift_cloud_client::PackageSelection {
                    manager: package.manager.clone(),
                    registry,
                    name: package.name.clone(),
                    version: Some(package.version.clone()),
                };
                if !selection.packages.contains(&package) {
                    selection.packages.push(package);
                }
            }
            CalleePackage::Runtime(runtime) => {
                let runtime = rift_cloud_client::RuntimeSelection {
                    runtime: runtime.runtime.clone(),
                    version: Some(runtime.version.clone()),
                };
                if !selection.runtimes.contains(&runtime) {
                    selection.runtimes.push(runtime);
                }
            }
            CalleePackage::StandardLibrary(_) => {}
        }
    }
    slot.clone().with_read_context(selection)
}

fn importer_context(
    context: &DependencyContext,
    registries: &rift_protocol::configuration::RegistryConfiguration,
) -> Result<rift_cloud_client::ReadContext, RiftError> {
    let mut selected = rift_cloud_client::ReadContext::default();
    let invalid = || {
        errors::server::read_invalid()
            .field("context")
            .violation("invalid importer owner or version")
            .error()
    };
    for entry in context.entries() {
        if entry.availability != PackageAvailability::Canonical {
            continue;
        }
        let version = entry.version.clone();
        if entry.manager == "stdlib" {
            selected.runtimes.push(rift_cloud_client::RuntimeSelection {
                runtime: entry.name.clone(),
                version,
            });
        } else if let Some(registry) = &entry.registry {
            let registry = Registry::parse(registry).map_err(|_| invalid())?;
            if registries.for_manager(&entry.manager).as_ref() != Some(&registry) {
                continue;
            }
            selected.packages.push(rift_cloud_client::PackageSelection {
                manager: entry.manager.clone(),
                registry,
                name: entry.name.clone(),
                version,
            });
        }
    }
    Ok(selected)
}

/// The feature a global read was refused for because the global API does not advertise it.
pub(crate) fn unadvertised_feature(error: &RiftError) -> Option<&str> {
    if error.slug().as_str() != "rift.client.configuration_invalid"
        || client_field(error, "field") != Some("feature")
    {
        return None;
    }
    client_field(error, "violation")
        .and_then(|value| value.strip_prefix("global API does not advertise feature: "))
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

pub(crate) fn failure_state(error: &RiftError) -> RouteState {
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
    use std::error::Error as _;
    use std::sync::{Arc, Mutex};

    use super::{
        DocumentIdentity, FailureKind, GlobalRoute, RouteState, SearchHit, SearchHitTarget,
        ServiceState, failure_state, page_window, search_hit_key, search_request,
    };
    use rift_dependency::DependencyContext;
    use rift_error::errors;
    use rift_protocol::read::GlobalFailureClass;
    use rift_ranking::{ParsedQuery, QueryPhase};

    #[test]
    fn all_scope_keeps_local_text_revisions_for_ranked_and_pattern_merges() {
        use rift_protocol::read::{Pagination, SearchParams, SearchResult};
        let revision =
            rift_protocol::revision::Revision::tree("aaaaaaaaaaaaaaaa.1").expect("revision");
        for scope in ["local", "all", "global"] {
            for pattern in [false, true] {
                let mut request = serde_json::json!({"scope": scope});
                request[if pattern { "pattern" } else { "query" }] = "beacon".into();
                let params: SearchParams = serde_json::from_value(request).expect("search");
                let local = SearchResult {
                    text_revisions: vec![Some(revision.clone())],
                    view: None,
                    revision: None,
                    results: Vec::new(),
                    pagination: Pagination::new(1, 10, 0),
                    warnings: Vec::new(),
                };
                let limit = rift_server::search_page_limit(&params).expect("limit");
                let merged = if pattern {
                    super::merge_patterns(
                        &params,
                        limit,
                        local,
                        super::GlobalPatternMatches::default(),
                    )
                } else {
                    super::merge_search(
                        &params,
                        limit,
                        local,
                        super::GlobalSearchCandidates::default(),
                    )
                    .expect("ranked merge")
                };
                let expected = if scope == "global" {
                    vec![]
                } else {
                    vec![Some(revision.clone())]
                };
                assert_eq!(merged.text_revisions, expected, "{scope} {pattern}");
            }
        }
    }

    #[test]
    fn selected_maven_position_source_round_trips_artifact_and_range() {
        use rift_protocol::identity::{SourceAddress, SymbolNamespace};
        use rift_protocol::source_bytes::selected_source_address;
        let owner = SymbolNamespace::registry_package(
            "maven",
            "repo.maven.apache.org/maven2",
            "com.acme:demo",
        )
        .expect("Maven owner");
        let unit =
            SourceAddress::released_file(&owner, "com/acme/Main.java").expect("Maven producer");
        assert_eq!(
            unit.released_path().expect("released path").0,
            owner.address_namespace()
        );
        for artifact in ["demo-1.0-sources.jar", "demo-1.0-tests.jar"] {
            let uri = SourceAddress::parse(&format!(
                "rift://source?namespace=maven&registry=repo.maven.apache.org/maven2&package=com.acme:demo&revision=1.0&artifact={artifact}&path=com/acme/Main.java#2-9"
            )).expect("selected position source");
            let position = rift_protocol::source_read::SourcePosition {
                unit: uri.without_range(),
                line: 0,
                character: 2,
            };
            let request = rift_protocol::source_read::FindDeclarationsParams {
                position_encoding: rift_protocol::source_read::PositionEncoding::Utf8,
                positions: vec![position.clone()],
            };
            let answer: rift_protocol::source_read::FindDeclarationsResult =
                serde_json::from_value(serde_json::json!({"results": [{
                    "outcome": "found", "position": position,
                    "fqdn": "rift://symbol/java#Main/main", "kind": "method_declaration",
                    "target_source": uri,
                }]}))
                .expect("Maven position answer");
            assert!(answer.is_valid_for(&request));
            let rift_protocol::source_read::DeclarationPositionResult::Found {
                target_source, ..
            } = &answer.results[0]
            else {
                panic!("a Maven declaration must be found");
            };
            let selected =
                super::released_source_lookup(target_source).expect("selected Maven source");
            assert_eq!(selected.owner, owner);
            let replayed = selected_source_address(
                &selected.span,
                &selected.revision,
                selected.origin.as_ref(),
            )
            .expect("replay selected position source");
            assert_eq!(replayed, uri);
        }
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
        let mut params: rift_protocol::symbol_read::SymbolCandidatesParams =
            serde_json::from_value(
                serde_json::json!({"fqdn": "rift://symbol/rust/app/parser#parse"}),
            )
            .expect("candidate request");
        params.include = [
            rift_protocol::symbol_read::SymbolSourceInclude::Documentation,
            rift_protocol::symbol_read::SymbolSourceInclude::Signatures,
        ]
        .into();
        let encoded = serde_json::to_value(&params).expect("canonical symbol request");
        assert_eq!(encoded["fqdn"], params.fqdn.as_str());
        assert!(encoded.get("name").is_none());
        assert_eq!(
            encoded["include"],
            serde_json::json!(["signatures", "documentation"])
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
        let matches = super::package_patterns(
            &client,
            &params,
            &[],
            (0, 1, || std::future::ready(Ok(Vec::new()))),
        )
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
                rift_protocol::read::SymbolAddress::parse(identity).expect("canonical symbol FQDN")
            });
        }
        hit
    }

    /// Each kind of project hit ranks under the identity the fusion keys it by, and a merge
    /// beside no package candidate answers every one of them.
    #[test]
    fn merge_search_ranks_every_kind_of_project_hit() {
        use rift_protocol::read::{SearchParams, SearchResult, SourceAddress};

        let example: SearchResult = authored_example();
        let unit = "rift://source?namespace=local&path=src/lib.rs";
        let mut unit_hit = example.results[0].clone();
        unit_hit.path = None;
        unit_hit.unit = Some(SourceAddress::parse(unit).expect("source address"));
        let documentation_hit = documentation_hits().remove(0);
        let revision = "9c1d4e7a2b8f03d5e6a1c4b7d9e2f0a3b5c8d1e4";
        let commit_hit: SearchHit = serde_json::from_value(serde_json::json!({
            "hit": {"target": "commit", "commit": {
                "revision": revision,
                "message": "Bound comparisons at 512 changed paths\n",
                "author": {"name": "Alice", "email": "alice@example.com"},
                "timestamp": "2026-09-22T14:03:11+02:00",
                "paths": ["crates/rift-server/src/change.rs"],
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
            "rift://symbol/rust/app/config#load_config",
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
            text_revisions: Vec::new(),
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
        use rift_protocol::read::{SearchParams, SearchResult, SourceAddress};

        let example: SearchResult = authored_example();
        let symbol = &example.results[0];
        let invalid = "rift://symbol/rust/app#%FF";
        let mut wire = serde_json::to_value(symbol).expect("symbol hit");
        wire["hit"]["symbol"]["fqdn"] = serde_json::json!(invalid);
        assert!(
            serde_json::from_value::<SearchHit>(wire).is_err(),
            "invalid symbol address is refused before merging: {invalid}"
        );
        let placed = "rift://symbol/rust/app/config#load_config";
        let with_unit = |hit: SearchHit, unit: &str| SearchHit {
            unit: Some(SourceAddress::parse(unit).expect("source address")),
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
                with_unit(
                    symbol.clone(),
                    "rift://source?namespace=local&revision=main&path=src/lib.rs",
                ),
                placed,
                errors::mcp::project_hit_unit_invalid::SLUG,
            ),
        ];
        let request = serde_json::json!({"query": "load_config"});
        let params: SearchParams = serde_json::from_value(request).expect("a search");
        let limit = rift_server::search_page_limit(&params).expect("an accepted limit");
        for (hit, label, slug) in cases {
            let local = SearchResult {
                text_revisions: Vec::new(),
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
    fn read_context(context: &Arc<DependencyContext>) -> super::ReadContext {
        super::ReadContext {
            context: Arc::clone(context),
            release: None,
        }
    }

    /// A lockfile entry states the registry its manifest requirement leaves open. A
    /// requirement alone, beside a lockfile entry of another registry or on a Git
    /// repository is not served.
    #[test]
    fn a_locked_registry_decides_for_the_requirement_that_names_none() {
        let locked = |registry: &str| {
            format!(
                "version = 1\n[[package]]\nname = 'greeting'\nversion = '1.0.0'\n\
                 source = {{registry = '{registry}'}}\n"
            )
        };
        let git = "[tool.uv.sources]\ngreeting = {git = 'https://git.example/greeting'}\n";
        let owner = rift_protocol::identity::SymbolNamespace::Package {
            manager: "pypi".to_owned(),
            registry: (),
            name: "greeting".to_owned(),
        };
        let root = std::path::Path::new("/workspace");
        for (case, sources, lockfile, served) in [
            (
                "locked at the served registry",
                "",
                Some(locked("https://pypi.org/simple")),
                Ok(true),
            ),
            (
                "locked at another registry",
                "",
                Some(locked("https://registry.example/simple")),
                Err(super::UnservedTarget),
            ),
            (
                "required from a Git repository",
                git,
                Some(locked("https://pypi.org/simple")),
                Err(super::UnservedTarget),
            ),
            ("not locked", "", None, Err(super::UnservedTarget)),
        ] {
            let manifest = format!(
                "[project]\nname = 'app'\nversion = '0.1.0'\n\
                 dependencies = ['greeting>=1']\n{sources}"
            );
            let entries = 1 + usize::from(lockfile.is_some());
            let files = [("pyproject.toml", Some(manifest)), ("uv.lock", lockfile)]
                .into_iter()
                .filter_map(|(name, text)| Some((root.join(name), text?)))
                .collect();
            let context = rift_dependency::resolve_context(
                root,
                &[rift_protocol::read::ProjectPath(
                    "pyproject.toml".to_owned(),
                )],
                rift_dependency::resolvers(),
                &mut RecordedFiles(files),
                &[],
            );
            let recorded: Vec<_> = context
                .entries()
                .iter()
                .filter(|entry| entry.name == "greeting")
                .collect();
            assert_eq!(recorded.len(), entries, "{case}: {recorded:?}");
            assert_eq!(
                super::served_entries(
                    &context,
                    &owner,
                    None,
                    &rift_protocol::configuration::RegistryConfiguration::default(),
                ),
                served,
                "{case}: {recorded:?}"
            );
        }
    }

    #[test]
    fn a_package_of_an_unserved_registry_is_not_selected() {
        let configured: Vec<_> = ["crates.io", "registry.example/releases"]
            .into_iter()
            .map(|registry| rift_protocol::dependencies::ConfiguredPackage {
                manager: "cargo".to_owned(),
                registry: Some(registry.to_owned()),
                name: "demo".to_owned(),
                version: Some("1.0.0".to_owned()),
                requirement: None,
            })
            .collect();
        let context = rift_dependency::resolve_context(
            std::path::Path::new("/workspace"),
            &[],
            &[],
            &mut NothingInputs,
            &configured,
        );
        let selected = super::importer_context(
            &context,
            &rift_protocol::configuration::RegistryConfiguration::default(),
        )
        .expect("importer context");
        let owners: Vec<_> = selected
            .packages
            .iter()
            .map(|package| package.registry.as_str())
            .collect();
        assert_eq!(owners, ["crates.io"]);
    }

    /// A context with nothing to resolve sends nothing: the route answers the service as
    /// available and builds no client.
    #[tokio::test]
    async fn a_context_with_nothing_to_resolve_routes_available_without_a_client() {
        let state = super::GlobalState::default();
        let configuration = rift_protocol::configuration::GlobalConfiguration::default();
        let context = Arc::new(DependencyContext::default());

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let route = state
            .route(&configuration, &read_context(&context), deadline)
            .await;

        assert_eq!(route.state, RouteState::Available);
        assert!(route.client.is_none());
        assert!(route.remote_packages.is_empty());
        assert!(route.warnings().is_empty());
    }

    /// Answers of one endpoint are not served once the client slot holds another.
    #[tokio::test]
    async fn an_endpoint_change_forgets_the_standard_library_answers_of_the_old_endpoint() {
        let state = super::GlobalState::default();
        let configuration = |endpoint: &str| rift_protocol::configuration::GlobalConfiguration {
            endpoint: endpoint.to_owned(),
            ..rift_protocol::configuration::GlobalConfiguration::default()
        };
        let key = (
            super::SymbolAddress::parse("rift://symbol/rust/std/fs#read_to_string")
                .expect("address"),
            rift_protocol::revision::Revision::parse("pkg:stdlib/rust@1.98.1").expect("release"),
            None,
        );
        let now = tokio::time::Instant::now();
        let (_, first) = state
            .client_generation(&configuration("https://one.example.test/rift/rest"))
            .await
            .expect("client");
        let ttl = std::time::Duration::from_secs(60);
        state.with_standard_answers(|answers| answers.miss(first, key.clone(), now, ttl));
        let (_, same) = state
            .client_generation(&configuration("https://one.example.test/rift/rest"))
            .await
            .expect("same client");
        assert_eq!(same, first);
        assert_eq!(
            state.with_standard_answers(|answers| answers.known(first, &key, now)),
            super::answers::Known::Missing
        );
        let (_, second) = state
            .client_generation(&configuration("https://two.example.test/rift/rest"))
            .await
            .expect("replaced client");
        assert_ne!(second, first);
        assert_eq!(
            state.with_standard_answers(|answers| answers.known(second, &key, now)),
            super::answers::Known::Unknown
        );
        // A response of the old endpoint that completes after the replacement is dropped.
        state.with_standard_answers(|answers| answers.miss(first, key.clone(), now, ttl));
        assert_eq!(
            state.with_standard_answers(|answers| answers.known(second, &key, now)),
            super::answers::Known::Unknown
        );
        assert_eq!(
            state.with_standard_answers(|answers| answers.known(first, &key, now)),
            super::answers::Known::Unknown
        );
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
        let context = Arc::new(DependencyContext::default().with_requested(
            &[rift_protocol::dependencies::RequestedPackage {
                manager: "cargo".to_owned(),
                registry: Some("crates.io".to_owned()),
                name: "demo".to_owned(),
                version: Some("1.0.0".to_owned()),
            }],
            rift_dependency::PACKAGES_MAX,
        ));

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let route = state
            .route(&configuration, &read_context(&context), deadline)
            .await;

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
                WarningCode::PublicationChanged,
                GlobalPageWarningCode::PublicationChanged,
            ),
            (
                WarningCode::FeatureUnavailable,
                GlobalPageWarningCode::FeatureUnavailable,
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
    fn importer_context_keeps_typescript_when_runtime_commands_fail() {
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
                libraries: &[
                    StandardLibrary::Rust,
                    StandardLibrary::Node,
                    StandardLibrary::Python,
                ],
                execution: true,
            },
            &mut NothingInputs,
        );
        context.add_standard_libraries(answer);

        let request = super::importer_context(
            &context,
            &rift_protocol::configuration::RegistryConfiguration::default(),
        )
        .expect("importer context");

        let sent: Vec<(String, String, Option<String>)> = request
            .packages
            .iter()
            .map(|entry| {
                (
                    entry.manager.clone(),
                    entry.name.clone(),
                    entry.version.as_ref().map(ToString::to_string),
                )
            })
            .collect();
        assert_eq!(
            sent,
            [(
                "npm".to_owned(),
                "typescript".to_owned(),
                Some("5.9.3".to_owned())
            )]
        );
        let runtimes: Vec<_> = request
            .runtimes
            .iter()
            .map(|entry| entry.runtime.as_str())
            .collect();
        assert_eq!(runtimes, ["python"]);
        for (runtime, command) in [("rust", "rustc --version"), ("node", "node --version")] {
            let reason = &context
                .degradations()
                .iter()
                .find(|item| item.resolver.as_str() == format!("stdlib/{runtime}"))
                .expect("failed command")
                .reason;
            assert!(
                reason.contains(command) && reason.contains("not on PATH"),
                "{reason}"
            );
        }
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
            Some("pkg:cargo/demo@1.0.0")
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
            Some("pkg:cargo/demo@1.0.0")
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
    fn route_warnings_order_the_global_state_then_degraded_and_unavailable() {
        let context = context_with_path_dependencies(2);
        let route =
            GlobalRoute::unanswered(&context, RouteState::Disabled, Arc::new(Mutex::new(None)));
        assert_eq!(
            warning_codes(&route),
            [
                "global_access_disabled",
                "package_context_degraded",
                "package_unavailable",
                "package_unavailable",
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
            unit: rift_protocol::identity::SourceAddress::parse(&format!("rift://source?namespace=pypi&registry=pypi.org&package={name}&revision=1.0.0&path={name}/core.py")).expect("selected source"),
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

    /// Positions past one request's size open the next request; every position is asked.
    #[test]
    fn positions_past_one_request_open_the_next() {
        use rift_cloud_client::PackageDeclarationRequestPositionEncoding as Encoding;

        let per_request = rift_cloud_client::DECLARATION_POSITIONS_MAX;
        let lines = 0..=u64::try_from(per_request).expect("the size fits a line");
        let requests = super::batched_positions(
            lines.map(|line| (Encoding::Utf8, position("greeting", line))),
        );
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].positions.len(), per_request);
        assert_eq!(
            requests[1]
                .positions
                .iter()
                .map(|position| position.line)
                .collect::<Vec<_>>(),
            vec![u64::try_from(per_request).expect("the size fits a line")]
        );
    }

    fn repeated_declaration(source: bool) -> Result<usize, rift_error::RiftError> {
        use serde_json::json;
        let params = serde_json::from_value(json!({
            "pattern": r"\w", "target": "symbol", "include": {"source":source}
        }))
        .expect("pattern request");
        let unit = "rift://source?namespace=cargo&package=demo&path=src/lib.rs";
        let package =
            json!({"manager":"cargo", "registry":"crates.io","name":"demo","version":"1.0.0"});
        let mut declaration: rift_protocol::read::SearchHit = serde_json::from_value(json!({
            "hit":{"target":"symbol","symbol":{
                "fqdn":"rift://symbol/rust/demo#run", "language":"rust","name":"run","kind":"function",
                "origin":{"location":"dependency","package":package,"source_kind":"authored"}
            }}, "matched_by":["content"],"range":{"start":0,"end":10240},"line":1,"unit":unit
        })).expect("declaration");
        declaration.source = source.then(|| "a".repeat(10240));
        let mut collected = super::PatternCollector::default();
        for start in 0..2000 {
            collected.push(&params, rift_cloud_client::PackagePatternMatch {
                package: serde_json::from_value(package.clone()).expect("package"),
                file: serde_json::from_value(json!({
                    "hit":{"target":"file","size":10240},"matched_by":["content"],"range":{"start":start,"end":start+1},"line":1,"unit":unit
                })).expect("file"),
                declaration: Some(declaration.clone())
            })?;
        }
        Ok(collected.matches.len())
    }

    #[test]
    fn package_matches_charge_one_declaration_once() -> Result<(), rift_error::RiftError> {
        assert_eq!(repeated_declaration(true)?, 1);
        Ok(())
    }

    #[test]
    fn package_matches_bound_retained_rows_without_source() -> Result<(), rift_error::RiftError> {
        assert_eq!(repeated_declaration(false)?, 1);
        Ok(())
    }

    fn collect_patterns(
        params: &rift_protocol::read::SearchParams,
        items: impl IntoIterator<Item = rift_cloud_client::PackagePatternMatch>,
    ) -> Vec<rift_cloud_client::PackagePatternMatch> {
        let mut collector = super::PatternCollector::default();
        for item in items {
            collector
                .push(params, item)
                .expect("within the match count");
        }
        collector.matches
    }

    /// A package declaration holding two matches answers once, at its first, and `target`
    /// selects the file hits, the declaration hits, or both. The package matches follow the
    /// project's, the page warnings follow the project's warnings, and the merged set pages
    /// under the request's `limit`.
    #[test]
    fn merged_patterns_answer_each_package_declaration_once_after_the_project() {
        use rift_protocol::read::{Pagination, ReadWarning, SearchHit, SearchParams, SearchResult};
        use serde_json::json;

        let unit = "rift://source?namespace=cargo&package=demo&path=src/lib.rs";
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
                "fqdn": "rift://symbol/rust/demo#helper_beacon",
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
                text_revisions: Vec::new(),
                view: None,
                revision: None,
                results: vec![project.clone()],
                pagination: Pagination::new(1, 10, 1),
                warnings: vec![ReadWarning::GlobalAccessDisabled],
            };
            let remote = super::GlobalPatternMatches {
                publication: None,
                matches: collect_patterns(&params, [matched(4), matched(14)]),
                warnings: vec![ReadWarning::GlobalPageWarning {
                    warning_code: rift_protocol::read::GlobalPageWarningCode::PublicationChanged,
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

        let facade = "rift://source?namespace=cargo&package=demo&path=src/facade.rs";
        let task = "rift://source?namespace=cargo&package=demo&path=src/task.rs";
        let package = json!({"manager": "cargo", "registry": "crates.io", "name": "demo", "version": "1.0.0"});
        let hit = |value: serde_json::Value| -> SearchHit {
            serde_json::from_value(value).expect("search hit fixture")
        };
        let declaration = |name: &str, unit: &str, start: u64, end: u64| {
            hit(json!({
                "hit": {"target": "symbol", "symbol": {
                    "fqdn": format!("rift://symbol/rust/demo#{name}"),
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
            text_revisions: Vec::new(),
            view: None,
            revision: None,
            results: Vec::new(),
            pagination: Pagination::new(1, 10, 0),
            warnings: Vec::new(),
        };
        let remote = super::GlobalPatternMatches {
            publication: None,
            matches: collect_patterns(
                &params,
                [
                    matched(facade, 28, &impl_block),
                    matched(facade, 40, &impl_block),
                    matched(task, 11, &task_struct),
                    matched(task, 24, &other),
                    matched(task, 30, &other),
                ],
            ),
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

        let unit = "rift://source?namespace=cargo&package=demo&path=src/lib.rs";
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
                    "fqdn": "rift://symbol/rust/demo#Task",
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
            text_revisions: Vec::new(),
            view: None,
            revision: None,
            results: Vec::new(),
            pagination: Pagination::new(1, 10, 0),
            warnings: Vec::new(),
        };
        let remote = super::GlobalPatternMatches {
            publication: None,
            matches: collect_patterns(&params, packages.iter().cloned().map(matched)),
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

    /// Every package warning rides the answer, behind the global warning.
    #[test]
    fn route_warnings_carry_every_dependency_warning() {
        let count = 12;
        let context = context_with_path_dependencies(count);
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
        assert_eq!(
            answered_codes
                .iter()
                .filter(|code| *code == "package_unavailable")
                .count(),
            count,
            "{answered_codes:?}"
        );
        assert_eq!(answered_codes[0], "package_context_degraded");
        let refused_codes = warning_codes(&refused);
        assert_eq!(refused_codes.len(), answered_codes.len() + 1);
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
            "contents":[{"uri":format!("{UNIT}#0-24"),"mimeType":"text/plain","text":STUB}],
            "syntax":[
                {"index":0,"unit":unit,"language":"python","kind":"function_definition","kinds":["declaration"],"range":{"start":6,"end":23}},
                {"index":1,"parent":0,"unit":unit,"language":"python","kind":"identifier","range":{"start":10,"end":13}}
            ]
        })).expect("source answer")
    }

    #[test]
    fn runtime_stub_sources_require_exact_bytes_and_unit() {
        let uri = SourceAddress::parse(&format!("{UNIT}#0-24")).expect("runtime source");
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
        let shifted = SourceAddress::parse(&format!("{UNIT}#5-24")).expect("shifted range");
        assert!(!captured_source_matches(&matching, &shifted, STUB));
        let unnamed = SourceAddress::parse(
            "rift://source?namespace=stdlib&runtime=cpython&revision=3.12.3&key=other",
        )
        .expect("fileless source");
        assert!(!captured_source_matches(&matching, &unnamed, STUB));
    }
}

/// One source read covering the selected contributions of one file and state.
#[derive(Debug)]
pub(crate) struct SelectedSource {
    /// Contributions the read covers, at the answer's revision.
    pub(crate) spans: Vec<rift_protocol::read::SourceUnitSpan>,
    /// Bytes and syntax of the covering range.
    pub(crate) read: rift_protocol::source_bytes::SourceRead,
}

fn source_syntax_unavailable() -> RiftError {
    errors::server::read_unavailable()
        .operation("source syntax")
        .detail("the selected source has no readable syntax")
        .error()
}

/// Reads selected candidate contributions through their exact source addresses.
pub(crate) async fn candidate_syntax(
    client: &GlobalClient,
    candidate: &rift_protocol::symbol_read::SymbolCandidate,
    publication: &mut rift_protocol::context::PublicationAgreement,
) -> Result<Vec<SelectedSource>, RiftError> {
    use rift_protocol::identity::SourceTarget;
    use rift_protocol::source_bytes::{
        ReadSourceParams, ReadSourceResult, SourceContent, SourceInclude,
    };
    candidate
        .sources
        .first()
        .ok_or_else(source_syntax_unavailable)?;
    let mut files: std::collections::BTreeMap<
        String,
        (
            rift_protocol::identity::SourceAddress,
            Vec<rift_protocol::read::SourceUnitSpan>,
        ),
    > = std::collections::BTreeMap::new();
    for source in &candidate.sources {
        let SourceTarget::Path(_) = source.uri.target() else {
            return Err(source_syntax_unavailable());
        };
        let range = source
            .uri
            .range()
            .cloned()
            .ok_or_else(source_syntax_unavailable)?;
        let span = rift_protocol::read::SourceUnitSpan {
            unit: source.uri.without_range(),
            range,
        };
        files
            .entry(source.uri.without_range().to_string())
            .or_insert_with(|| (source.uri.without_range(), Vec::new()))
            .1
            .push(span);
    }
    let mut result = Vec::new();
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
            return errors::server::search_coverage_unavailable()
                .operation("source syntax")
                .fail();
        };
        if read.syntax.is_none()
            || !matches!(read.contents.as_slice(), [SourceContent::Text { .. }])
        {
            return Err(source_syntax_unavailable());
        }
        result.push(SelectedSource {
            spans: spans.clone(),
            read,
        });
    }
    Ok(result)
}

#[cfg(test)]
mod source_syntax_tests {
    use rift_protocol::identity::SourceAddress;

    /// A service over `root` that reads its dependency context statically.
    fn static_reads(
        root: &std::path::Path,
    ) -> Result<rift_server::ReadService, Box<dyn std::error::Error>> {
        use rift_core::{LanguageFileSelections, SourceVisibility, TextFileInclusion};
        use rift_protocol::configuration::HistoryConfiguration;
        use rift_protocol::dependencies::{DependenciesConfiguration, DependencyResolution};
        Ok(rift_server::ReadService::build_with_languages(
            root,
            rift_index::WorkspaceIndexLimits::default(),
            &SourceVisibility::default(),
            &TextFileInclusion::default(),
            &LanguageFileSelections::default(),
            HistoryConfiguration::default(),
            DependenciesConfiguration {
                resolution: DependencyResolution::Static,
                ..DependenciesConfiguration::default()
            },
        )?)
    }

    fn projection(
        id: &rift_protocol::identity::SymbolAddress,
        uri: &SourceAddress,
        read: &rift_protocol::source_bytes::SourceRead,
    ) -> Result<rift_search::sparql::GraphAnswer, Box<dyn std::error::Error>> {
        use rift_search::sparql::{
            GraphDataset, GraphLimits, GraphQuery, QueryCancellation, RevisionIri, SyntaxLocation,
        };
        let limits = GraphLimits::default();
        let mut builder = GraphDataset::builder(limits);
        builder.insert_contribution_syntax(
            id,
            &RevisionIri::of(&rift_protocol::revision::Revision::tree(
                "0000000000000000.1",
            )?)?,
            SyntaxLocation {
                unit: &uri.without_range(),
                range: uri.range().ok_or("contribution range")?,
            },
            read,
            true,
        )?;
        let dataset = builder.build();
        let query = GraphQuery::parse(
            "SELECT ?index ?kind ?parent ?source { ?n a :SyntaxElement ; :index ?index ; :kind ?kind ; :source ?source OPTIONAL { ?n :parent/:index ?parent } } ORDER BY ?index",
            &limits,
        )?;
        dataset
            .evaluate(&query, &QueryCancellation::default())?
            .map_err(|reason| format!("{reason:?}").into())
    }

    #[test]
    fn source_metadata_matches_local_placement_for_nested_and_equal_range_nodes()
    -> Result<(), Box<dyn std::error::Error>> {
        use rift_protocol::source_bytes::{ReadSourceParams, ReadSourceResult, SourceInclude};
        for (text, names) in [
            (
                "pub mod lamp { pub fn light() -> u8 { 1 + 2 } }\n",
                vec!["lamp", "light"],
            ),
            ("pub fn beacon() {}", vec!["beacon"]),
            (
                "pub mod lamp {\r\n    pub fn light() -> u8 { 1 + 2 }\r\n}\r\n",
                vec!["lamp", "light"],
            ),
        ] {
            let root = tempfile::tempdir()?;
            std::fs::write(
                root.path().join("Cargo.toml"),
                "[package]\nname='probe'\nversion='1.0.0'\n[lib]\npath='lib.rs'\n",
            )?;
            std::fs::write(root.path().join("lib.rs"), text)?;
            std::fs::File::options()
                .write(true)
                .open(root.path().join("lib.rs"))?
                .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))?;
            let reads = static_reads(root.path())?;
            let mut request = ReadSourceParams::bytes(SourceAddress::parse(
                "rift://source?namespace=local&path=lib.rs",
            )?);
            request.include.insert(SourceInclude::Syntax);
            let policy = reads.source_policy().ok_or("source policy")?;
            let cache = rift_index::WorkspaceContentCache::default();
            let ReadSourceResult::Read(read) = reads.read_source(&request, policy, &cache)? else {
                panic!("source bytes")
            };
            let elements = read.syntax.as_ref().expect("established syntax");
            for name in names {
                let id = crate::server::declared_fqdn(&reads, name)?;
                let params = serde_json::from_value(serde_json::json!({
                    "fqdn": id,
                }))?;
                let rift_protocol::symbol_read::SymbolCandidatesResult { candidates, .. } =
                    reads.symbol_candidates(&params, &reads.local_context()?)?;
                for source in candidates
                    .into_iter()
                    .flat_map(|candidate| candidate.sources)
                {
                    let mut selected = ReadSourceParams::bytes(source.uri.clone());
                    selected.include.insert(SourceInclude::Syntax);
                    let ReadSourceResult::Read(local) =
                        reads.read_source(&selected, policy, &cache)?
                    else {
                        panic!("selected syntax")
                    };
                    let local = projection(&id, &source.uri, &local)?;
                    let remote = projection(&id, &source.uri, &read)?;
                    assert_eq!(
                        remote, local,
                        "same placement, indexes, parents and bytes for {name}"
                    );
                    if name == "lamp" {
                        let rift_search::sparql::GraphAnswer::Solutions(table) = remote else {
                            panic!("syntax rows")
                        };
                        assert!(!table.rows.iter().flatten().flatten().any(|term| matches!(term, rift_search::sparql::GraphTerm::Literal { value, .. } if value == "function_item")));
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
}
