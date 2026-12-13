//! Bounded client for Rift global package data.

mod cache;
pub mod contract;
pub mod edges;
mod failure;
mod flows;
mod pattern;
mod read_context;
mod response;
pub mod search;
mod source;
mod symbol;
/// Opt-out controls for existing requests.
pub mod telemetry;
pub use read_context::{PackageSelection, ReadContext, RepositorySelection, RuntimeSelection};

#[cfg(test)]
#[path = "telemetry/request_tests.rs"]
mod telemetry_requests_tests;

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use reqwest::{
    Client as HttpClient, StatusCode, Url,
    header::{
        ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, ETAG, HeaderMap, HeaderValue,
        RETRY_AFTER, WWW_AUTHENTICATE,
    },
};
use rift_error::RiftError;
use serde::Serialize;
use tokio::{
    sync::{Mutex, RwLock, Semaphore},
    time::{Instant, sleep, timeout_at},
};

#[expect(
    missing_docs,
    reason = "generated contract source preserves generator output"
)]
#[allow(
    clippy::all,
    clippy::match_same_arms,
    clippy::missing_errors_doc,
    clippy::must_use_candidate,
    clippy::wildcard_imports,
    unreachable_pub,
    unused_imports,
    reason = "generated wire types stay private behind the bounded runtime"
)]
#[rustfmt::skip]
mod generated;
pub use generated::{
    Capabilities, Documentation, DocumentationBlock, DocumentationBlockKind,
    DocumentationContentIdentity, DocumentationFormat, DocumentationHit, DocumentationLicense,
    DocumentationSelectionReason, DocumentationSource, DocumentationSourceFormat,
    DocumentationSourceIdentity, DocumentationStage, DocumentationWarningKind,
    EdgeInclude as PackageSearchRequestInclude, EdgeKind, ExactKind, Extensions,
    IdentifierMatchClass, Language, NamespaceStats, NotebookCellIdentity, NotebookCellKind,
    PackageAvailability, PackageContextEntry, PackageDocumentationHit,
    PackageDocumentationHitContributingField, PackageIdentity, PackagePatternDeclaration,
    PackagePatternHit, PackagePatternPage, PackagePatternRequest, PackagePatternRequestInclude,
    PackageSearchHit, PackageSearchHitContributingField, PackageSearchRequest,
    PackageSearchRequestPhase, PackageSearchRequestTarget, Parameter,
    PositionEncoding as PackageDeclarationRequestPositionEncoding, ProblemDetails, QueryTerm,
    ReadBounds, SearchPackagesRequest, SearchPackagesRequestQuery, SearchPackagesResponse,
    SearchTraversal, SearchUnavailable, Signature, SignatureLink, SourceKind, SourceLocationKind,
    SourceUnitId, Stats, Symbol, SymbolKind, SymbolOrigin, TextRange, TraversalDirection,
    TypeBinding, TypeBindingOrigin, TypeBindingRole, TypeExpression, Warning, WarningCode,
};
pub mod domain;
pub use domain::{PackagePatternMatch, PackageSearchCandidate};
pub use pattern::PATTERN_PAGE_FILES_MAX;
pub use search::{PackageSearchItem, PackageSearchPage};

/// Most positions one declaration request carries.
pub const DECLARATION_POSITIONS_MAX: usize = rift_protocol::source_read::SOURCE_POSITIONS_MAX;

/// Largest line or character one source position carries.
pub const POSITION_COMPONENT_MAX: u64 = rift_protocol::source_read::SOURCE_POSITION_MAX;

/// Default bound for bytes one encoded request body carries.
// The 4 MiB configuration default fits a 32-bit usize.
#[allow(clippy::cast_possible_truncation)]
pub const REQUEST_BODY_BYTES_MAX: usize =
    rift_protocol::configuration::GLOBAL_REQUEST_BYTES_DEFAULT as usize;
/// Default bound for bytes one response body carries.
// The 32 MiB configuration default fits a 32-bit usize.
#[allow(clippy::cast_possible_truncation)]
pub const RESPONSE_BODY_BYTES_MAX: usize =
    rift_protocol::configuration::GLOBAL_RESPONSE_BYTES_DEFAULT as usize;
/// Fewest attempts one request allows.
pub const ATTEMPTS_MIN: u32 = 1;
/// Most attempts one request allows.
pub const ATTEMPTS_MAX: u32 = 5;
/// Most entries one dependency context carries, the contract's `maxItems`. A context request
/// also respects the smaller bound the service advertises, which the client learns before it
/// sends one.
pub const DEPENDENCY_ENTRIES_MAX: usize = 20_000;
/// Most characters one package manager name carries, the contract's `maxLength`.
pub const PACKAGE_MANAGER_CHARS_MAX: usize = 128;
/// Most characters one package name carries, the contract's `maxLength`.
pub const PACKAGE_NAME_CHARS_MAX: usize = 4_096;

/// Most characters one canonical registry endpoint carries.
pub const PACKAGE_REGISTRY_CHARS_MAX: usize = 4_096;
/// Most characters one package version, or one version requirement, carries: the contract's
/// `maxLength`.
pub const PACKAGE_VERSION_CHARS_MAX: usize = 4_096;
/// Most characters one capability name, package manager name, or revision label in the
/// capabilities and page metadata carries.
const LABEL_CHARS_MAX: usize = 128;
/// A capability feature a server advertises in `supported_features`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Feature {
    /// `/v1/search` answers ranked declarations.
    Search,
    /// `/v1/symbols` reads candidate declarations.
    Symbols,
    /// Search answers documentation blocks.
    DocumentationSearch,
    /// Symbol reads attach documentation.
    SymbolDocumentation,
    /// `/v1/search` answers a request naming `pattern`.
    Patterns,
    /// `/v1/sources` answers a request naming `positions`.
    Declarations,
    /// `/v1/edges` answers edge reads.
    Edges,
    /// `/v1/flows` answers flows between a pair of symbols.
    Flows,
    /// `/v1/sources` reads selected bytes and syntax.
    Sources,
}

impl Feature {
    /// The name `supported_features` lists.
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::Search => "search",
            Self::Symbols => "symbols",
            Self::DocumentationSearch => "documentation_search",
            Self::SymbolDocumentation => "symbol_documentation",
            Self::Patterns => "patterns",
            Self::Declarations => "declarations",
            Self::Edges => "edges",
            Self::Flows => "flows",
            Self::Sources => "sources",
        }
    }
}
/// Most characters one query or symbol `name` carries, the unit the contract's `maxLength`
/// counts for both, and the ceiling of the advertised `query_bytes_max`, which counts UTF-8
/// bytes.
pub const QUERY_BYTES_MAX: usize = 4_096;
/// Most terms one query carries.
pub const QUERY_TERMS_MAX: usize = 32;
/// Most characters one query term carries, the unit the contract's `maxLength` counts for
/// `text`, and the ceiling of the advertised `query_term_bytes_max`, which counts UTF-8
/// bytes.
pub const QUERY_TERM_BYTES_MAX: usize = 256;
/// Most identifiers one query carries.
pub const IDENTIFIERS_MAX: usize = 16;
/// Most UTF-8 bytes one query identifier carries.
pub const IDENTIFIER_BYTES_MAX: usize = 4_096;
/// Most packages one read carries.
pub const PACKAGES_MAX: usize = 20_000;
/// Fewest entries one requested page carries.
pub const PAGE_LIMIT_MIN: i64 = 1;
/// Most entries one requested page carries.
///
/// A paged read asks for the smaller of its limit and the advertised `page_limit_max`, so one
/// client pages against a server advertising 200 and reads one page per search phase against a
/// server advertising 1,000.
pub const PAGE_LIMIT_MAX: i64 = rift_protocol::read::GLOBAL_MAX_RESULTS.cast_signed();
/// Most warnings one page assembly retains.
pub const WARNINGS_MAX: usize = 32;
/// Most characters one page warning's `detail` carries.
pub const WARNING_DETAIL_CHARS_MAX: usize = rift_protocol::read::GLOBAL_WARNING_DETAIL_CHARS_MAX;
/// Default bound for UTF-8 bytes one source payload carries.
// The 1 MiB configuration default fits a 32-bit usize.
#[allow(clippy::cast_possible_truncation)]
pub const SOURCE_BYTES_MAX: usize =
    rift_protocol::configuration::GLOBAL_SOURCE_BYTES_DEFAULT as usize;
/// Most candidates one page assembly retains.
pub const CANDIDATE_POOL_MAX: usize = 1_000;
/// Most UTF-8 bytes one retained response header carries.
pub const RESPONSE_HEADER_BYTES_MAX: usize = 256;

const DEFAULT_ENDPOINT: &str = "https://api.volar.sh/rift/rest";
const RATE_LIMIT_LIMIT: &str = "ratelimit-limit";
const RATE_LIMIT_REMAINING: &str = "ratelimit-remaining";
const RATE_LIMIT_RESET: &str = "ratelimit-reset";

/// Accepted global client settings.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Config {
    /// Opt-out settings checked before each network request.
    pub telemetry: telemetry::Policy,
    /// Whether global access is enabled.
    pub enabled: bool,
    /// Absolute base URL joined with generated operation paths.
    pub endpoint: String,
    /// Environment variable that can hold a bearer token.
    pub token_env: String,
    /// Connection timeout for each attempt.
    pub connect_timeout: Duration,
    /// Total operation deadline across every attempt and delay.
    pub request_timeout: Duration,
    /// Most attempts one operation makes.
    pub attempts: u32,
    /// Most HTTP requests this client runs at once.
    pub max_in_flight: usize,
    /// Most bytes one encoded request body carries, also bounded by capabilities.
    pub max_request: usize,
    /// Most bytes one response body carries, also bounded by capabilities.
    pub max_response: usize,
    /// Most UTF-8 bytes one source payload carries, also bounded by capabilities.
    pub max_source: usize,
    /// Most original symbol records in one edge page.
    pub max_symbols: usize,
    /// Most original source units in one edge page.
    pub max_sources: usize,
    /// Most symbol FQDNs one edge request's `fqdn` names.
    pub max_ids: usize,
    /// Most selected kinds in one edge request.
    pub max_kinds: usize,
    /// Most edge projections in one edge group.
    pub max_edges: usize,
    /// Most occurrence projections in one edge group.
    pub max_occurrences: usize,
    /// Local ceiling for the lifetime of cached catalog capabilities.
    pub capabilities_ttl: Duration,
    /// Lifetime for one unavailable state.
    pub failure_ttl: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            telemetry: telemetry::Policy::of_process(std::path::Path::new(".")),
            enabled: true,
            endpoint: DEFAULT_ENDPOINT.to_owned(),
            token_env: "RIFT_API_TOKEN".to_owned(),
            connect_timeout: Duration::from_secs(3),
            request_timeout: Duration::from_secs(15),
            attempts: 3,
            max_in_flight: 4,
            max_request: REQUEST_BODY_BYTES_MAX,
            max_response: RESPONSE_BODY_BYTES_MAX,
            max_source: SOURCE_BYTES_MAX,
            max_symbols: usize::from(rift_protocol::configuration::GLOBAL_SYMBOLS_DEFAULT),
            max_sources: usize::from(rift_protocol::configuration::GLOBAL_SOURCES_DEFAULT),
            max_ids: usize::from(rift_protocol::configuration::GLOBAL_IDS_DEFAULT),
            max_kinds: usize::from(rift_protocol::configuration::GLOBAL_KINDS_DEFAULT),
            max_edges: usize::from(rift_protocol::configuration::GLOBAL_EDGES_DEFAULT),
            max_occurrences: usize::from(rift_protocol::configuration::GLOBAL_OCCURRENCES_DEFAULT),
            capabilities_ttl: Duration::from_mins(15),
            failure_ttl: Duration::from_secs(30),
        }
    }
}

impl TryFrom<&rift_protocol::configuration::GlobalConfiguration> for Config {
    type Error = RiftError;

    fn try_from(
        value: &rift_protocol::configuration::GlobalConfiguration,
    ) -> Result<Self, Self::Error> {
        let attempts = u32::try_from(value.attempts).map_err(|source| {
            failure::configuration_source("attempts", "outside configured bounds", source)
        })?;
        let max_in_flight = usize::try_from(value.max_in_flight).map_err(|source| {
            failure::configuration_source("max_in_flight", "outside configured bounds", source)
        })?;
        let config = Self {
            telemetry: telemetry::Policy::of_process(std::path::Path::new(".")),
            enabled: value.enabled,
            endpoint: value.endpoint.clone(),
            token_env: value.token_env.clone(),
            connect_timeout: Duration::from_millis(value.connect_timeout.milliseconds()),
            request_timeout: Duration::from_millis(value.request_timeout.milliseconds()),
            attempts,
            max_in_flight,
            max_request: usize::try_from(value.max_request.bytes()).map_err(|source| {
                failure::configuration_source("max_request", "outside configured bounds", source)
            })?,
            max_response: usize::try_from(value.max_response.bytes()).map_err(|source| {
                failure::configuration_source("max_response", "outside configured bounds", source)
            })?,
            max_source: usize::try_from(value.max_source.bytes()).map_err(|source| {
                failure::configuration_source("max_source", "outside configured bounds", source)
            })?,
            max_symbols: usize::try_from(value.max_symbols).map_err(|source| {
                failure::configuration_source("max_symbols", "outside configured bounds", source)
            })?,
            max_sources: usize::try_from(value.max_sources).map_err(|source| {
                failure::configuration_source("max_sources", "outside configured bounds", source)
            })?,
            max_ids: usize::try_from(value.max_ids).map_err(|source| {
                failure::configuration_source("max_ids", "outside configured bounds", source)
            })?,
            max_kinds: usize::try_from(value.max_kinds).map_err(|source| {
                failure::configuration_source("max_kinds", "outside configured bounds", source)
            })?,
            max_edges: usize::try_from(value.max_edges).map_err(|source| {
                failure::configuration_source("max_edges", "outside configured bounds", source)
            })?,
            max_occurrences: usize::try_from(value.max_occurrences).map_err(|source| {
                failure::configuration_source(
                    "max_occurrences",
                    "outside configured bounds",
                    source,
                )
            })?,
            capabilities_ttl: Duration::from_millis(value.resolution_ttl.milliseconds()),
            failure_ttl: Duration::from_millis(value.failure_ttl.milliseconds()),
        };
        if config.enabled {
            validate_config(&config)?;
            validate_endpoint(&config.endpoint)?;
        }
        Ok(config)
    }
}

/// Bounded status and headers retained from one HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResponseMeta {
    /// HTTP status code.
    pub status: u16,
    /// Response media type when valid UTF-8 and within its bound.
    pub content_type: Option<String>,
    /// Entity tag when present.
    pub etag: Option<String>,
    /// Cache policy when present.
    pub cache_control: Option<String>,
    /// Authentication challenge when present.
    pub www_authenticate: Option<String>,
    /// Retry delay when present.
    pub retry_after: Option<String>,
    /// Rate limit when present.
    pub rate_limit_limit: Option<String>,
    /// Remaining rate limit when present.
    pub rate_limit_remaining: Option<String>,
    /// Rate limit reset time when present.
    pub rate_limit_reset: Option<String>,
}

/// Bounded REST client for global package data.
#[derive(Clone)]
pub struct GlobalClient {
    inner: Arc<Inner>,
    read_context: ReadContext,
}

/// Capability discovery holds one catalog request at a time.
const CAPABILITIES_FLIGHT_LOCK: &str = "global.capabilities";

struct Inner {
    http: HttpClient,
    endpoint: Url,
    enabled: bool,
    config: Config,
    permits: Arc<Semaphore>,
    capabilities: RwLock<Option<CachedCapabilities>>,
    capabilities_flight: Mutex<()>,
    failure: RwLock<Option<CachedFailure>>,
    cache_entry_counts: Arc<[AtomicU64; cache::COUNTS]>,
    _cache_entry_reading: Option<rift_tracing::ObservationGuard>,
}

#[derive(Clone)]
struct CachedCapabilities {
    value: Capabilities,
    expires: Instant,
}

/// The failure that marked the endpoint unavailable, which every request answers until
/// `expires`, so a later read reports the class the first one met.
struct CachedFailure {
    error: RiftError,
    expires: Instant,
}

struct RawResponse {
    status: StatusCode,
    body: Vec<u8>,
    meta: ResponseMeta,
}

/// Search pages assembled under one capability and candidate bound.
#[derive(Debug, Clone, PartialEq)]
pub struct PackageSearchPages {
    /// Ordered, duplicate-free candidates.
    pub items: Vec<PackageSearchItem>,
    /// First distinct warnings in page order.
    pub warnings: Vec<Warning>,
    /// Analyzer revision shared by every page.
    pub analyzer_revision: String,
    /// Corpus revision shared by every page.
    pub corpus_revision: String,
    /// Documentation revision shared by every page that returns documentation.
    pub documentation_revision: Option<String>,
    /// Original captured view and expiry shared by every page.
    pub view: rift_protocol::symbol_read::CapturedView,
}

impl GlobalClient {
    /// Builds one client and captures the configured credential value.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when enabled settings or credentials are invalid.
    pub fn new(config: Config) -> Result<Self, RiftError> {
        let token = if config.enabled {
            read_token(&config.token_env)?
        } else {
            None
        };
        Self::new_with_token(config, token)
    }

    fn new_with_token(config: Config, token: Option<String>) -> Result<Self, RiftError> {
        if config.enabled {
            validate_config(&config)?;
        }
        let endpoint = if config.enabled {
            validate_endpoint(&config.endpoint)?
        } else {
            validate_endpoint(DEFAULT_ENDPOINT)?
        };
        let token = if config.enabled {
            token.map(validate_token).transpose()?
        } else {
            None
        };
        let mut builder = HttpClient::builder()
            .connect_timeout(config.connect_timeout)
            .redirect(reqwest::redirect::Policy::none());
        if let Some(value) = token.as_deref() {
            let mut headers = HeaderMap::new();
            let authorization = format!("Bearer {value}");
            let header = HeaderValue::from_str(&authorization).map_err(|error| {
                failure::configuration_source(
                    "token",
                    "token cannot form a bounded authorization header",
                    error,
                )
            })?;
            headers.insert(AUTHORIZATION, header);
            builder = builder.default_headers(headers);
        }
        let http = builder.build().map_err(|error| {
            failure::configuration_source("http client", "building HTTP client failed", error)
        })?;
        let enabled = config.enabled;
        let max_in_flight = config.max_in_flight;
        let cache_entry_counts = Arc::new(std::array::from_fn(|_| AtomicU64::new(0)));
        let cache_entry_reading = cache::observe(&cache_entry_counts);
        Ok(Self {
            read_context: ReadContext::default(),
            inner: Arc::new(Inner {
                http,
                endpoint,
                enabled,
                permits: Arc::new(Semaphore::new(max_in_flight)),
                capabilities: RwLock::new(None),
                capabilities_flight: Mutex::new(()),
                failure: RwLock::new(None),
                cache_entry_counts,
                _cache_entry_reading: cache_entry_reading,
                config,
            }),
        })
    }

    /// Configured endpoint, normalized as a URL.
    #[must_use]
    pub fn endpoint(&self) -> &Url {
        &self.inner.endpoint
    }

    /// Selects importer owners and versions for every read made through this clone.
    ///
    /// # Errors
    /// Refuses invalid or excessive context selections.
    pub fn with_read_context(&self, context: ReadContext) -> Result<Self, RiftError> {
        context.validate()?;
        Ok(Self {
            inner: Arc::clone(&self.inner),
            read_context: context,
        })
    }

    /// Reads active bounds and features from the catalog statistics endpoint.
    ///
    /// # Errors
    /// Returns an error when access is disabled or catalog capabilities are unavailable.
    pub async fn capabilities(&self) -> Result<Capabilities, RiftError> {
        if let Some(error) = self.recorded_failure().await {
            return Err(error);
        }
        if let Some(value) = self.fresh_capabilities().await {
            return Ok(value);
        }
        let _flight = rift_tracing::lock(CAPABILITIES_FLIGHT_LOCK)
            .acquire(self.inner.capabilities_flight.lock())
            .await;
        if let Some(value) = self.fresh_capabilities().await {
            return Ok(value);
        }
        let result = self.stats().await.map(|stats| stats.capabilities);
        self.observed(result).await
    }

    /// Most importer selections a read may carry under the advertised bound.
    ///
    /// # Errors
    /// Returns an error when catalog capabilities are unavailable.
    pub async fn dependency_entries_max(&self) -> Result<usize, RiftError> {
        Ok(self.capabilities().await?.dependency_entries_max())
    }

    async fn fresh_capabilities(&self) -> Option<Capabilities> {
        self.inner
            .capabilities
            .read()
            .await
            .as_ref()
            .filter(|cached| cached.expires > Instant::now())
            .map(|cached| cached.value.clone())
    }

    /// Reads catalog namespaces, counts and active capabilities.
    ///
    /// # Errors
    /// Returns an error when access is disabled or the catalog answer is invalid.
    pub async fn stats(&self) -> Result<Stats, RiftError> {
        if !self.inner.enabled {
            return Err(failure::configuration_invalid(
                "enabled",
                "global client disabled",
            ));
        }
        let raw = self
            .request(
                contract::Endpoint::Stats,
                None,
                self.inner.config.max_response,
            )
            .await?;
        let response::Parsed { value, meta, .. } = response::stats(raw)?;
        validate_stats(&value)?;
        let ttl = bounded_capabilities_ttl(&self.inner.config, &meta);
        *self.inner.capabilities.write().await = Some(CachedCapabilities {
            value: value.capabilities.clone(),
            expires: Instant::now() + ttl,
        });
        self.inner.cache_entry_counts[cache::CAPABILITIES].store(1, Ordering::Relaxed);
        *self.inner.failure.write().await = None;
        self.inner.cache_entry_counts[cache::FAILURE].store(0, Ordering::Relaxed);
        Ok(value)
    }

    /// Reads one package search page.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the request or answer breaks the contract, or the endpoint is
    /// unavailable.
    pub async fn search_packages(
        &self,
        request: &PackageSearchRequest,
        limit: i64,
        page: u64,
    ) -> Result<PackageSearchPage, RiftError> {
        rift_tracing::traced!(component = "global", operation = "search_packages", async {
            if !self.inner.enabled {
                return Err(failure::configuration_invalid(
                    "enabled",
                    "global client disabled",
                ));
            }
            validate_search_request(request)?;
            validate_numbered_page(limit, page)?;
            let capabilities = self.capabilities().await?;
            validate_search_request_for_capabilities(request, limit, &capabilities)?;
            let body = serialize_body(request, self.inner.config.max_request)?;
            validate_body_for_capabilities(&body, &capabilities, self.inner.config.max_request)?;
            let query = rift_protocol::read::GlobalPageParams {
                page,
                max_results: limit.cast_unsigned(),
            };
            let raw = match self
                .request_with_query(
                    contract::Endpoint::Search,
                    body,
                    &query,
                    active_response_body_bytes_max(&capabilities, self.inner.config.max_response),
                )
                .await
            {
                Ok(raw) => raw,
                Err(error) => {
                    return self.observed(Err(error)).await;
                }
            };
            let response::Parsed { value: page, .. } = match response::search(raw) {
                Ok(parsed) => parsed,
                Err(error) => {
                    return self.observed(Err(error)).await;
                }
            };
            if let Err(error) =
                validate_search_page(request, &capabilities, &page, self.inner.config.max_source)
            {
                return self.observed(Err(error)).await;
            }
            validate_pagination(
                &page.pagination,
                limit.cast_unsigned(),
                query.page,
                page.items.len(),
            )?;
            if request
                .revision
                .as_ref()
                .is_some_and(|revision| revision != &page.revision)
            {
                return Err(failure::response_invalid(
                    "search_packages",
                    "revision",
                    "indexed revision changed",
                    None,
                ));
            }
            Ok(page)
        })
        .await
    }

    /// Reads package search pages through the active candidate bound, asking each page for the
    /// smaller of `limit` and the advertised `page_limit_max`.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when any page is unavailable, changes revision, repeats an identity,
    /// or reports invalid pagination.
    pub async fn search_packages_pages(
        &self,
        request: &PackageSearchRequest,
        limit: i64,
    ) -> Result<PackageSearchPages, RiftError> {
        rift_tracing::traced!(
            component = "global",
            operation = "search_packages_pages",
            async {
                validate_search_request(request)?;
                validate_numbered_page(limit, 1)?;
                let capabilities = self.capabilities().await?;
                let limit = advertised_page_limit(limit, &capabilities);
                validate_search_request_for_capabilities(request, limit, &capabilities)?;
                let candidate_max = bounded_candidate_pool(&capabilities);
                let mut page_number = 1;
                let mut hits = Vec::new();
                let mut warnings = Vec::new();
                let mut revisions = None;
                let mut captured_view = None;
                let mut captured_request = request.clone();
                let mut seen_identities = HashSet::new();
                loop {
                    let page = self
                        .search_packages(&captured_request, limit, page_number)
                        .await?;
                    if let Some(view) = &captured_view {
                        if view != &page.view {
                            return self
                                .observed(Err(failure::response_invalid(
                                    "search_packages_pages",
                                    "view",
                                    "captured view changed between pages",
                                    None,
                                )))
                                .await;
                        }
                    } else {
                        captured_request.view = Some(page.view.id.as_str().to_owned());
                        captured_request.revision = Some(page.revision.clone());
                        captured_view = Some(page.view.clone());
                    }
                    if let Err(error) = validate_assembled_revision(
                        &mut revisions,
                        &page.analyzer_revision,
                        &page.corpus_revision,
                        page.documentation_revision.as_deref(),
                    ) {
                        return self.observed(Err(error)).await;
                    }
                    let pages = page.pagination.pages;
                    extend_warnings(&mut warnings, page.warnings);
                    for hit in page.items {
                        let identity = search_hit_identity(&hit)?;
                        if !seen_identities.insert(identity) {
                            return self
                                .observed(Err(failure::response_invalid(
                                    "search_packages_pages",
                                    "duplicate_item",
                                    "field failed validation",
                                    None,
                                )))
                                .await;
                        }
                        hits.push(hit);
                        if hits.len() >= candidate_max {
                            return search_pages(hits, warnings, revisions, captured_view);
                        }
                    }
                    if page_number >= pages {
                        return search_pages(hits, warnings, revisions, captured_view);
                    }
                    page_number += 1;
                }
            }
        )
        .await
    }

    async fn request_with_query<Q: Serialize + Sync + ?Sized>(
        &self,
        operation: contract::Endpoint,
        body: Vec<u8>,
        query: &Q,
        response_body_bytes_max: usize,
    ) -> Result<RawResponse, RiftError> {
        self.request_inner(operation, Some(body), Some(query), response_body_bytes_max)
            .await
    }

    async fn request(
        &self,
        operation: contract::Endpoint,
        body: Option<Vec<u8>>,
        response_body_bytes_max: usize,
    ) -> Result<RawResponse, RiftError> {
        self.request_inner::<()>(operation, body, None, response_body_bytes_max)
            .await
    }

    async fn contextual_body(&self, body: Option<Vec<u8>>) -> Result<Option<Vec<u8>>, RiftError> {
        let body = if self.read_context == ReadContext::default() {
            body
        } else {
            body.map(|body| {
                let mut value: serde_json::Value =
                    serde_json::from_slice(&body).map_err(|error| {
                        failure::request_invalid_source(
                            "read context",
                            "context",
                            "invalid request JSON",
                            error,
                        )
                    })?;
                let selected = serde_json::to_value(&self.read_context).map_err(|error| {
                    failure::request_invalid_source(
                        "read context",
                        "context",
                        "invalid context JSON",
                        error,
                    )
                })?;
                if value
                    .get("context")
                    .is_some_and(|context| !context.is_null() && context != &selected)
                {
                    return Err(failure::request_invalid(
                        "read context",
                        "context",
                        "conflicting owner selections",
                    ));
                }
                value["context"] = selected;
                serialize_body(&value, self.inner.config.max_request)
            })
            .transpose()?
        };
        if let Some(body) = &body
            && let Some(capabilities) = self.fresh_capabilities().await
        {
            self.read_context
                .validate_limit(capabilities.dependency_entries_max())?;
            validate_body_for_capabilities(body, &capabilities, self.inner.config.max_request)?;
        }
        Ok(body)
    }

    async fn request_inner<Q: Serialize + Sync + ?Sized>(
        &self,
        operation: contract::Endpoint,
        body: Option<Vec<u8>>,
        query: Option<&Q>,
        response_body_bytes_max: usize,
    ) -> Result<RawResponse, RiftError> {
        let body = self.contextual_body(body).await?;
        let deadline = Instant::now() + self.inner.config.request_timeout;
        let attempts = self.inner.config.attempts;
        let span = rift_tracing::info_span!(
            "global.request",
            component = "global",
            operation = operation.operation_id(),
            request_count = rift_tracing::empty!(),
            response_bytes = rift_tracing::empty!(),
            status = rift_tracing::empty!(),
            retry_count = rift_tracing::empty!(),
        );
        let record = span.clone();
        span.instrument(async move {
            let mut attempt = 0;
            loop {
                attempt += 1;
                let result = timeout_at(
                    deadline,
                    self.send_once(operation, body.as_deref(), query, response_body_bytes_max),
                )
                .await;
                let response = match result {
                    Ok(Ok(response)) => response,
                    Ok(Err(error)) => {
                        if failure::retryable_connection(&error)
                            && attempt < attempts
                            && Instant::now() < deadline
                        {
                            continue;
                        }
                        record_request_span(&record, attempt, None);
                        return Err(error);
                    }
                    Err(source) => {
                        record_request_span(&record, attempt, None);
                        return Err(failure::request_source(
                            operation.operation_id(),
                            "global request deadline elapsed",
                            source,
                        ));
                    }
                };
                rift_tracing::debug!(
                    operation = operation.operation_id(),
                    attempt,
                    retry_count = attempt.saturating_sub(1),
                    status = response.status.as_u16(),
                    response_bytes = response.body.len(),
                    "global response"
                );
                if !terminal_read_outcome(operation, &response)
                    && should_retry(response.status, attempt, attempts)
                {
                    rift_tracing::debug!(
                        operation = operation.operation_id(),
                        attempt,
                        status = response.status.as_u16(),
                        "retrying global request"
                    );
                    if let Some(delay) = retry_delay(&response.meta) {
                        if delay >= deadline.saturating_duration_since(Instant::now()) {
                            record_request_span(&record, attempt, Some(&response));
                            return Ok(response);
                        }
                        if let Err(source) = timeout_at(deadline, sleep(delay)).await {
                            record_request_span(&record, attempt, None);
                            return Err(failure::request_source(
                                operation.operation_id(),
                                "global request deadline elapsed",
                                source,
                            ));
                        }
                    }
                    continue;
                }
                record_request_span(&record, attempt, Some(&response));
                return Ok(response);
            }
        })
        .await
    }

    async fn send_once<Q: Serialize + Sync + ?Sized>(
        &self,
        operation: contract::Endpoint,
        body: Option<&[u8]>,
        query: Option<&Q>,
        response_body_bytes_max: usize,
    ) -> Result<RawResponse, RiftError> {
        let _permit =
            self.inner.permits.acquire().await.map_err(|error| {
                failure::request_cancelled_source(operation.operation_id(), error)
            })?;
        let url = make_url(&self.inner.endpoint, operation.path());
        let method = operation.method();
        let mut request = self
            .inner
            .http
            .request(method, url)
            .header(ACCEPT, "application/json, application/problem+json")
            .header("rift-api-version", "2");
        if self.inner.config.telemetry.disabled().await {
            request = request.header(reqwest::header::DNT, "1");
        }
        if let Some(query) = query {
            request = request.query(query);
        }
        if let Some(body) = body {
            request = request
                .header(CONTENT_TYPE, "application/json")
                .body(body.to_vec());
        }
        let mut response = request.send().await.map_err(|error| {
            if error.is_timeout() && error.is_connect() {
                failure::request_source(
                    operation.operation_id(),
                    "global request deadline elapsed",
                    error,
                )
            } else {
                failure::request_source(
                    operation.operation_id(),
                    "global endpoint connection failed",
                    error,
                )
            }
        })?;
        let status = response.status();
        let meta = ResponseMeta::from_headers(status, response.headers())?;
        if let Some(size) = response.content_length()
            && size > response_body_bytes_max as u64
        {
            let bytes = usize::try_from(size).unwrap_or(usize::MAX);
            return Err(failure::body_limit(
                operation.operation_id(),
                "response",
                bytes,
                response_body_bytes_max,
            ));
        }
        let mut body_bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            failure::request_source(
                operation.operation_id(),
                "global endpoint connection failed",
                error,
            )
        })? {
            let next = body_bytes.len().saturating_add(chunk.len());
            if next > response_body_bytes_max {
                return Err(failure::body_limit(
                    operation.operation_id(),
                    "response",
                    next,
                    response_body_bytes_max,
                ));
            }
            body_bytes.extend_from_slice(&chunk);
        }
        if status.is_success()
            && status != StatusCode::NO_CONTENT
            && !is_media(&meta, "application/json")
        {
            return Err(failure::response_invalid(
                operation.operation_id(),
                "content_type",
                &format!("invalid response media type: {:?}", meta.content_type),
                Some(status.as_u16()),
            ));
        }
        Ok(RawResponse {
            status,
            body: body_bytes,
            meta,
        })
    }

    /// Hands `result` back, first recording its failure as the one every request answers
    /// for `failure_ttl`. A refusal of the request itself states nothing about the endpoint,
    /// so it answers that request alone.
    async fn observed<T>(&self, result: Result<T, RiftError>) -> Result<T, RiftError> {
        if let Err(error) = &result
            && !failure::refuses_request_alone(error)
        {
            let mut failure = self.inner.failure.write().await;
            *failure = Some(CachedFailure {
                error: error.clone(),
                expires: Instant::now() + self.inner.config.failure_ttl,
            });
            self.inner.cache_entry_counts[cache::FAILURE].store(1, Ordering::Relaxed);
            drop(failure);
        }
        result
    }

    /// The failure the endpoint answers while it is marked unavailable.
    async fn recorded_failure(&self) -> Option<RiftError> {
        self.inner
            .failure
            .read()
            .await
            .as_ref()
            .filter(|failure| failure.expires > Instant::now())
            .map(|failure| failure.error.clone())
    }
}

fn record_request_span(
    span: &rift_tracing::Span,
    request_count: u32,
    response: Option<&RawResponse>,
) {
    span.record("request_count", request_count);
    span.record("retry_count", request_count.saturating_sub(1));
    if let Some(response) = response {
        span.record("status", response.status.as_u16());
        span.record("response_bytes", response.body.len());
    }
}

impl ResponseMeta {
    fn from_headers(status: StatusCode, headers: &HeaderMap) -> Result<Self, RiftError> {
        Ok(Self {
            status: status.as_u16(),
            content_type: header_text(headers, CONTENT_TYPE.as_str(), "content_type")?,
            etag: header_text(headers, ETAG.as_str(), "etag")?,
            cache_control: header_text(headers, CACHE_CONTROL.as_str(), "cache_control")?,
            www_authenticate: header_text(headers, WWW_AUTHENTICATE.as_str(), "www_authenticate")?,
            retry_after: header_text(headers, RETRY_AFTER.as_str(), "retry_after")?,
            rate_limit_limit: header_text(headers, RATE_LIMIT_LIMIT, "rate_limit_limit")?,
            rate_limit_remaining: header_text(
                headers,
                RATE_LIMIT_REMAINING,
                "rate_limit_remaining",
            )?,
            rate_limit_reset: header_text(headers, RATE_LIMIT_RESET, "rate_limit_reset")?,
        })
    }
}

fn capabilities_bounds_valid(value: &Capabilities) -> bool {
    let bounds = &value.bounds;
    usize::try_from(rift_protocol::configuration::GLOBAL_REQUEST_BYTES_MAX)
        .is_ok_and(|maximum| positive_within(bounds.request_body_bytes_max, maximum))
        && usize::try_from(rift_protocol::configuration::GLOBAL_RESPONSE_BYTES_MAX)
            .is_ok_and(|maximum| positive_within(bounds.response_body_bytes_max, maximum))
        && positive_within(bounds.dependency_entries_max, DEPENDENCY_ENTRIES_MAX)
        && positive_within(bounds.query_bytes_max, QUERY_BYTES_MAX)
        && positive_within(bounds.query_terms_max, QUERY_TERMS_MAX)
        && positive_within(bounds.query_term_bytes_max, QUERY_TERM_BYTES_MAX)
        && positive_within(bounds.identifiers_max, IDENTIFIERS_MAX)
        && positive_within(bounds.identifier_bytes_max, IDENTIFIER_BYTES_MAX)
        && positive_within(bounds.packages_max, PACKAGES_MAX)
        && (PAGE_LIMIT_MIN..=PAGE_LIMIT_MAX).contains(&bounds.page_limit_min)
        && (PAGE_LIMIT_MIN..=PAGE_LIMIT_MAX).contains(&bounds.page_limit_max)
        && (PAGE_LIMIT_MIN..=PAGE_LIMIT_MAX).contains(&bounds.page_limit_default)
        && positive_within(bounds.candidate_pool_max, CANDIDATE_POOL_MAX)
        && positive_within(bounds.warnings_max, WARNINGS_MAX)
        && usize::try_from(rift_protocol::configuration::GLOBAL_SOURCE_BYTES_MAX)
            .is_ok_and(|maximum| positive_within(bounds.source_bytes_max, maximum))
        && bounds.page_limit_min <= bounds.page_limit_max
        && bounds.page_limit_default >= bounds.page_limit_min
        && bounds.page_limit_default <= bounds.page_limit_max
}

fn valid_labels(values: &[String]) -> bool {
    values.len() <= 32
        && values
            .iter()
            .all(|value| within_characters(value, LABEL_CHARS_MAX))
        && values.iter().collect::<HashSet<_>>().len() == values.len()
}

fn validate_stats(value: &Stats) -> Result<(), RiftError> {
    validate_capabilities(&value.capabilities)?;
    if value.namespaces.len() > 32
        || value
            .namespaces
            .windows(2)
            .any(|pair| pair[0].namespace >= pair[1].namespace)
        || value.namespaces.iter().any(|entry| {
            !within_characters(&entry.namespace, LABEL_CHARS_MAX)
                || !valid_labels(&entry.features)
                || entry
                    .features
                    .iter()
                    .any(|feature| !value.capabilities.supported_features.contains(feature))
        })
    {
        return Err(failure::response_invalid(
            "stats",
            "namespaces",
            "catalog namespaces or features failed validation",
            None,
        ));
    }
    Ok(())
}

fn validate_capabilities(value: &Capabilities) -> Result<(), RiftError> {
    for (field, values) in [
        (
            "supported_package_managers",
            &value.supported_package_managers,
        ),
        ("supported_features", &value.supported_features),
    ] {
        if !valid_labels(values) {
            return Err(failure::response_invalid(
                "validate_capabilities",
                field,
                "field failed validation",
                None,
            ));
        }
    }
    if !within_characters(&value.analyzer_revision, LABEL_CHARS_MAX)
        || !within_characters(&value.corpus_revision, LABEL_CHARS_MAX)
    {
        return Err(failure::response_invalid(
            "validate_capabilities",
            "revision",
            "field failed validation",
            None,
        ));
    }
    let documentation_supported = supports_feature(value, Feature::DocumentationSearch)
        || supports_feature(value, Feature::SymbolDocumentation);
    if documentation_supported
        != value
            .documentation_revision
            .as_deref()
            .is_some_and(valid_revision_digest)
    {
        return Err(failure::response_invalid(
            "validate_capabilities",
            "documentation_revision",
            "field failed validation",
            None,
        ));
    }
    if !capabilities_bounds_valid(value) {
        return Err(failure::response_invalid(
            "validate_capabilities",
            "bounds",
            "field failed validation",
            None,
        ));
    }
    let known_fields = ["name", "qualified_name", "documentation", "signature"];
    if (supports_feature(value, Feature::Search) || !value.required_search_fields.is_empty())
        && (value.required_search_fields.len() != known_fields.len()
            || known_fields.iter().any(|required| {
                !value
                    .required_search_fields
                    .iter()
                    .any(|field| field == required)
            }))
    {
        return Err(failure::response_invalid(
            "validate_capabilities",
            "required_search_fields",
            "field failed validation",
            None,
        ));
    }
    Ok(())
}

fn supports_feature(capabilities: &Capabilities, feature: Feature) -> bool {
    capabilities
        .supported_features
        .iter()
        .any(|supported| supported == feature.name())
}

/// Refuses a read whose `feature` the capabilities do not advertise.
fn require_feature(capabilities: &Capabilities, feature: Feature) -> Result<(), RiftError> {
    if supports_feature(capabilities, feature) {
        return Ok(());
    }
    Err(failure::configuration_invalid(
        "feature",
        &format!("global API does not advertise feature: {}", feature.name()),
    ))
}

fn valid_revision_digest(value: &str) -> bool {
    value.len() == 8
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn validate_search_request_for_capabilities(
    request: &PackageSearchRequest,
    limit: i64,
    capabilities: &Capabilities,
) -> Result<(), RiftError> {
    require_feature(capabilities, Feature::Search)?;
    if let Some(context) = &request.context {
        context.validate_limit(capabilities.dependency_entries_max())?;
    }
    let target = request
        .target
        .as_ref()
        .unwrap_or(&PackageSearchRequestTarget::Symbol);
    if matches!(
        target,
        PackageSearchRequestTarget::Documentation | PackageSearchRequestTarget::All
    ) {
        require_feature(capabilities, Feature::DocumentationSearch)?;
    }
    let bounds = &capabilities.bounds;
    if request
        .query
        .as_ref()
        .is_some_and(|query| query.len() > smaller_bound(bounds.query_bytes_max, QUERY_BYTES_MAX))
    {
        return Err(failure::request_invalid(
            "validate_search_request_for_capabilities",
            "query",
            "field failed validation",
        ));
    }
    let terms = request.terms.as_deref().unwrap_or_default();
    if terms.len() > smaller_bound(bounds.query_terms_max, QUERY_TERMS_MAX)
        || terms.iter().any(|term| {
            term.text.len() > smaller_bound(bounds.query_term_bytes_max, QUERY_TERM_BYTES_MAX)
        })
    {
        return Err(failure::request_invalid(
            "validate_search_request_for_capabilities",
            "terms",
            "field failed validation",
        ));
    }
    let identifiers = request.identifiers.as_deref().unwrap_or_default();
    if identifiers.len() > smaller_bound(bounds.identifiers_max, IDENTIFIERS_MAX)
        || identifiers.iter().any(|identifier| {
            identifier.len() > smaller_bound(bounds.identifier_bytes_max, IDENTIFIER_BYTES_MAX)
        })
    {
        return Err(failure::request_invalid(
            "validate_search_request_for_capabilities",
            "identifiers",
            "field failed validation",
        ));
    }
    validate_read_bounds(
        request.packages.as_ref().map_or(0, Vec::len),
        limit,
        capabilities,
    )
}

fn validate_read_bounds(
    packages: usize,
    limit: i64,
    capabilities: &Capabilities,
) -> Result<(), RiftError> {
    let bounds = &capabilities.bounds;
    if packages > smaller_bound(bounds.packages_max, PACKAGES_MAX) {
        return Err(failure::request_invalid(
            "validate_read_bounds",
            "packages",
            "field failed validation",
        ));
    }
    if limit < bounds.page_limit_min || limit > bounds.page_limit_max {
        return Err(failure::request_invalid(
            "validate_read_bounds",
            "max_results",
            "field failed validation",
        ));
    }
    Ok(())
}

/// Whether every warning's `detail`, when present, holds 1 to `WARNING_DETAIL_CHARS_MAX`
/// characters.
fn warning_details_within_bound(warnings: &[Warning]) -> bool {
    warnings.iter().all(|warning| {
        warning
            .detail
            .as_ref()
            .is_none_or(|detail| within_characters(detail, WARNING_DETAIL_CHARS_MAX))
    })
}

impl Capabilities {
    /// Most owner selections one read carries under these capabilities: the smaller of
    /// the advertised `dependency_entries_max` and [`DEPENDENCY_ENTRIES_MAX`]. The client
    /// uses this bound for owner selections carried in `context`.
    #[must_use]
    pub fn dependency_entries_max(&self) -> usize {
        smaller_bound(self.bounds.dependency_entries_max, DEPENDENCY_ENTRIES_MAX)
    }
}

fn validate_search_request(request: &PackageSearchRequest) -> Result<(), RiftError> {
    if let Some(context) = &request.context {
        context.validate()?;
    }
    if let Some(query) = request.query.as_deref() {
        validate_search_lexical_request(request, query)?;
    } else if request.traversal.is_none()
        || request.terms.is_some()
        || request.identifiers.is_some()
        || request.phase.is_some()
    {
        return Err(failure::request_invalid(
            "validate_search_request",
            "query",
            "field failed validation",
        ));
    }
    validate_search_traversal_request(request)?;
    if let Some(view) = request.view.as_deref() {
        rift_protocol::symbol_read::CapturedViewId::parse(view).map_err(|source| {
            failure::request_invalid_source(
                "validate_search_request",
                "view",
                "field failed validation",
                source,
            )
        })?;
    }
    validate_packages(request.packages.as_deref().unwrap_or_default())
}

fn validate_search_lexical_request(
    request: &PackageSearchRequest,
    query: &str,
) -> Result<(), RiftError> {
    bounded_nonempty_characters(query, QUERY_BYTES_MAX, "query")?;
    let terms = request.terms.as_deref().ok_or_else(|| {
        failure::request_invalid(
            "validate_search_request",
            "terms",
            "field failed validation",
        )
    })?;
    let identifiers = request.identifiers.as_deref().ok_or_else(|| {
        failure::request_invalid(
            "validate_search_request",
            "identifiers",
            "field failed validation",
        )
    })?;
    let phase = request.phase.as_ref().ok_or_else(|| {
        failure::request_invalid(
            "validate_search_request",
            "phase",
            "field failed validation",
        )
    })?;
    if terms.is_empty() || terms.len() > QUERY_TERMS_MAX {
        return Err(failure::request_invalid(
            "validate_search_request",
            "terms",
            "field failed validation",
        ));
    }
    for term in terms {
        bounded_nonempty_characters(&term.text, QUERY_TERM_BYTES_MAX, "term")?;
        if term.phrase && term.prefix {
            return Err(failure::request_invalid(
                "validate_search_request",
                "phrase_prefix",
                "field failed validation",
            ));
        }
        if term.prefix
            && term
                .text
                .chars()
                .filter(|character| character.is_alphanumeric())
                .count()
                < 3
        {
            return Err(failure::request_invalid(
                "validate_search_request",
                "prefix",
                "field failed validation",
            ));
        }
    }
    if identifiers.len() > IDENTIFIERS_MAX
        || identifiers
            .iter()
            .any(|value| value.is_empty() || value.len() > IDENTIFIER_BYTES_MAX)
    {
        return Err(failure::request_invalid(
            "validate_search_request",
            "identifiers",
            "field failed validation",
        ));
    }
    if matches!(phase, PackageSearchRequestPhase::Broad)
        && terms.iter().filter(|term| !term.phrase).count() < 2
    {
        return Err(failure::request_invalid(
            "validate_search_request",
            "broad_phase",
            "field failed validation",
        ));
    }
    Ok(())
}

fn validate_search_traversal_request(request: &PackageSearchRequest) -> Result<(), RiftError> {
    let Some(traversal) = &request.traversal else {
        return Ok(());
    };
    if request
        .target
        .as_ref()
        .is_some_and(|target| target != &PackageSearchRequestTarget::Symbol)
        || !(1..=rift_protocol::search::SEARCH_TRAVERSAL_DEPTH_MAX).contains(
            &traversal
                .depth
                .unwrap_or(rift_protocol::search::SEARCH_TRAVERSAL_DEPTH_DEFAULT),
        )
        || traversal
            .kinds
            .as_ref()
            .is_some_and(|kinds| kinds.len() > rift_protocol::search::SEARCH_TRAVERSAL_KINDS_MAX)
    {
        return Err(failure::request_invalid(
            "validate_search_request",
            "traversal",
            "field failed validation",
        ));
    }
    let seed = traversal.seed.as_deref().ok_or_else(|| {
        failure::request_invalid(
            "validate_search_request",
            "traversal.seed",
            "field failed validation",
        )
    })?;
    for (field, value) in [
        ("traversal.seed", Some(seed)),
        ("traversal.to", traversal.to.as_deref()),
    ] {
        let Some(value) = value else { continue };
        let identity = rift_protocol::identity::SymbolFqdn::parse(value).map_err(|source| {
            failure::request_invalid_source(
                "validate_search_request",
                field,
                "field failed validation",
                source,
            )
        })?;
        if !matches!(
            identity.namespace(),
            rift_protocol::identity::SymbolNamespace::Package { .. }
                | rift_protocol::identity::SymbolNamespace::Runtime { .. }
        ) {
            return Err(failure::request_invalid(
                "validate_search_request",
                field,
                "field failed validation",
            ));
        }
    }
    Ok(())
}

/// Checks contract character bounds and the validated exact defining registry owner.
fn validate_package_identity(package: &PackageIdentity) -> Result<(), RiftError> {
    bounded_nonempty_characters(
        &package.manager,
        PACKAGE_MANAGER_CHARS_MAX,
        "package_manager",
    )?;
    bounded_nonempty_characters(&package.name, PACKAGE_NAME_CHARS_MAX, "package_name")?;
    bounded_nonempty_characters(&package.registry, PACKAGE_REGISTRY_CHARS_MAX, "registry")?;
    bounded_nonempty_characters(
        &package.version,
        PACKAGE_VERSION_CHARS_MAX,
        "package_version",
    )?;
    domain::package_identity(package)
        .namespace()
        .map(|_| ())
        .map_err(|source| {
            failure::request_invalid_source(
                "validate_package_identity",
                "package",
                "field failed validation",
                source,
            )
        })
}

fn validate_packages(packages: &[PackageIdentity]) -> Result<(), RiftError> {
    if packages.len() > PACKAGES_MAX {
        return Err(failure::request_invalid(
            "validate_packages",
            "packages",
            "field failed validation",
        ));
    }
    let mut seen = HashSet::new();
    for package in packages {
        validate_package_identity(package)?;
        if !seen.insert((
            package.manager.as_str(),
            package.registry.as_str(),
            package.name.as_str(),
            package.version.as_str(),
        )) {
            return Err(failure::request_invalid(
                "validate_packages",
                "duplicate_package",
                "field failed validation",
            ));
        }
    }
    Ok(())
}

/// The page size one paged read asks for: the caller's limit, cut to the advertised
/// `page_limit_max`.
fn advertised_page_limit(limit: i64, capabilities: &Capabilities) -> i64 {
    limit.min(capabilities.bounds.page_limit_max)
}

fn validate_search_page_metadata(
    request: &PackageSearchRequest,
    capabilities: &Capabilities,
    page: &PackageSearchPage,
) -> Result<bool, RiftError> {
    chrono::DateTime::parse_from_rfc3339(&page.view.expires_at).map_err(|source| {
        failure::response_source(
            "validate_search_page",
            "view.expires_at",
            "invalid captured view expiry",
            None,
            source,
        )
    })?;
    if request
        .view
        .as_deref()
        .is_some_and(|view| view != page.view.id.as_str())
    {
        return Err(failure::response_invalid(
            "validate_search_page",
            "view",
            "captured view does not match request",
            None,
        ));
    }
    let target = request
        .target
        .as_ref()
        .unwrap_or(&PackageSearchRequestTarget::Symbol);
    let documentation_requested = matches!(
        target,
        PackageSearchRequestTarget::Documentation | PackageSearchRequestTarget::All
    );
    PageMetadata {
        analyzer_revision: &page.analyzer_revision,
        corpus_revision: &page.corpus_revision,
        documentation_revision: page.documentation_revision.as_deref(),
        warnings: &page.warnings,
    }
    .validate(capabilities, documentation_requested)?;
    Ok(documentation_requested)
}

fn validate_search_documentation_hit(
    request: &PackageSearchRequest,
    capabilities: &Capabilities,
    hit: &generated::PackageDocumentationHit,
    selection: Option<&HashSet<(String, String, String, String)>>,
    source_bytes_max: usize,
    documentation_requested: bool,
    documentation_bytes: &mut usize,
) -> Result<(), RiftError> {
    validate_package_identity(&hit.package).map_err(|source| {
        failure::response_source(
            "validate_search_page",
            "package",
            "field failed validation",
            None,
            source,
        )
    })?;
    if hit.source.is_some() && !includes_source(request) {
        return Err(failure::response_invalid(
            "validate_search_page",
            "source",
            "field failed validation",
            None,
        ));
    }
    *documentation_bytes += hit.source.as_ref().map_or(0, String::len);
    validate_documentation_source_bytes(
        hit.source.as_ref().map_or(0, String::len),
        smaller_bound(capabilities.bounds.source_bytes_max, source_bytes_max),
    )?;
    validate_documentation_bytes(*documentation_bytes)?;
    if !documentation_requested
        || !supports_feature(capabilities, Feature::DocumentationSearch)
        || selection.is_some_and(|packages| !packages.contains(&package_key(&hit.package)))
    {
        return Err(failure::response_invalid(
            "validate_search_page",
            "documentation",
            "field failed validation",
            None,
        ));
    }
    if hit.contributing_fields.is_empty() {
        return Err(failure::response_invalid(
            "validate_search_page",
            "contributing_fields",
            "field failed validation",
            None,
        ));
    }
    PackageSearchCandidate::try_from(PackageSearchItem::Documentation(Box::new(hit.clone())))?;
    Ok(())
}

fn validate_search_page(
    request: &PackageSearchRequest,
    capabilities: &Capabilities,
    page: &PackageSearchPage,
    source_bytes_max: usize,
) -> Result<(), RiftError> {
    let documentation_requested = validate_search_page_metadata(request, capabilities, page)?;
    let target = request
        .target
        .as_ref()
        .unwrap_or(&PackageSearchRequestTarget::Symbol);
    let packages: HashSet<_> = request
        .packages
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(package_key)
        .collect();
    let selection = (!packages.is_empty()).then_some(&packages);
    let mut seen = HashSet::new();
    let mut documentation_bytes = 0_usize;
    for hit in &page.items {
        match hit {
            PackageSearchItem::Search(hit) => {
                if target == &PackageSearchRequestTarget::Documentation {
                    return Err(failure::response_invalid(
                        "validate_search_page",
                        "target",
                        "field failed validation",
                        None,
                    ));
                }
                if hit.source.is_some() && !includes_source(request) {
                    return Err(failure::response_invalid(
                        "validate_search_page",
                        "source",
                        "field failed validation",
                        None,
                    ));
                }
                validate_canonical_hit(
                    &hit.package,
                    &hit.symbol,
                    HitLocation {
                        unit: &hit.unit,
                        range: &hit.range,
                        line: hit.line,
                        source: hit.source.as_deref(),
                    },
                    selection,
                    smaller_bound(capabilities.bounds.source_bytes_max, source_bytes_max),
                )?;
                validate_search_match_class(request, hit)?;
            }
            PackageSearchItem::Documentation(hit) => validate_search_documentation_hit(
                request,
                capabilities,
                hit,
                selection,
                source_bytes_max,
                documentation_requested,
                &mut documentation_bytes,
            )?,
            PackageSearchItem::Symbol(hit) => {
                validate_canonical_search_hit(
                    request,
                    capabilities,
                    hit,
                    selection,
                    source_bytes_max,
                )?;
            }
        }
        let key = search_hit_identity(hit)?;
        if !seen.insert(key) {
            return Err(failure::response_invalid(
                "validate_search_page",
                "duplicate_item",
                "field failed validation",
                None,
            ));
        }
    }
    Ok(())
}

fn validate_canonical_search_hit(
    request: &PackageSearchRequest,
    capabilities: &Capabilities,
    hit: &rift_protocol::read::SearchHit,
    packages: Option<&HashSet<(String, String, String, String)>>,
    source_bytes_max: usize,
) -> Result<(), RiftError> {
    let candidate =
        PackageSearchCandidate::try_from(PackageSearchItem::Symbol(Box::new(hit.clone())))?;
    if request.target.as_ref() == Some(&PackageSearchRequestTarget::Documentation) {
        return Err(failure::response_invalid(
            "validate_search_page",
            "target",
            "field failed validation",
            None,
        ));
    }
    if let Some(packages) = packages {
        let admitted = candidate.package.as_ref().is_some_and(|package| {
            packages.contains(&(
                package.manager.clone(),
                package.registry.clone(),
                package.name.clone(),
                package.version.clone(),
            ))
        });
        if !admitted {
            return Err(failure::response_invalid(
                "validate_search_page",
                "package",
                "field failed validation",
                None,
            ));
        }
    }
    if hit.source.as_ref().is_some_and(|source| {
        !includes_source(request)
            || source.len() > smaller_bound(capabilities.bounds.source_bytes_max, source_bytes_max)
    }) {
        return Err(failure::response_invalid(
            "validate_search_page",
            "source",
            "field failed validation",
            None,
        ));
    }
    if hit.range.is_some() != hit.line.is_some()
        || hit
            .range
            .as_ref()
            .is_some_and(|range| range.end < range.start)
        || hit.line == Some(0)
        || hit.source.is_some() && hit.range.is_none()
    {
        return Err(failure::response_invalid(
            "validate_search_page",
            "location",
            "field failed validation",
            None,
        ));
    }
    let distance = hit
        .traversal_path
        .as_ref()
        .map(|path| u64::try_from(path.len()))
        .transpose()
        .map_err(|source| {
            failure::response_source(
                "validate_search_page",
                "traversal_path",
                "field failed validation",
                None,
                source,
            )
        })?;
    if hit.distance != distance
        || distance
            .is_some_and(|distance| distance > rift_protocol::search::SEARCH_TRAVERSAL_DEPTH_MAX)
    {
        return Err(failure::response_invalid(
            "validate_search_page",
            "traversal_path",
            "field failed validation",
            None,
        ));
    }
    Ok(())
}

fn validate_documentation_source_bytes(bytes: usize, maximum: usize) -> Result<(), RiftError> {
    if bytes > maximum {
        return Err(failure::response_invalid(
            "validate_documentation_source_bytes",
            "source",
            "field failed validation",
            None,
        ));
    }
    Ok(())
}

fn validate_documentation_bytes(bytes: usize) -> Result<(), RiftError> {
    if bytes > rift_protocol::documentation::DOCUMENTATION_EXCERPT_BYTES_MAX as usize {
        return Err(failure::response_invalid(
            "validate_documentation_bytes",
            "source",
            "field failed validation",
            None,
        ));
    }
    Ok(())
}

struct PageMetadata<'a> {
    analyzer_revision: &'a str,
    corpus_revision: &'a str,
    documentation_revision: Option<&'a str>,
    warnings: &'a [Warning],
}

impl PageMetadata<'_> {
    fn validate(
        &self,
        capabilities: &Capabilities,
        documentation_required: bool,
    ) -> Result<(), RiftError> {
        if !within_characters(self.analyzer_revision, LABEL_CHARS_MAX)
            || self.corpus_revision != capabilities.corpus_revision
        {
            return Err(failure::response_invalid(
                "validate",
                "revision",
                "field failed validation",
                None,
            ));
        }
        match (
            self.documentation_revision,
            capabilities.documentation_revision.as_deref(),
        ) {
            (Some(actual), Some(expected))
                if actual == expected && valid_revision_digest(actual) => {}
            (None, _) if !documentation_required => {}
            _ => {
                return Err(failure::response_invalid(
                    "validate",
                    "documentation_revision",
                    "field failed validation",
                    None,
                ));
            }
        }
        if self.warnings.len() > smaller_bound(capabilities.bounds.warnings_max, WARNINGS_MAX)
            || !warning_details_within_bound(self.warnings)
        {
            return Err(failure::response_invalid(
                "validate",
                "warnings",
                "field failed validation",
                None,
            ));
        }
        Ok(())
    }
}

fn includes_source(request: &PackageSearchRequest) -> bool {
    request
        .include
        .as_ref()
        .and_then(|include| include.source)
        .unwrap_or_default()
}

#[derive(Clone, Copy)]
struct HitLocation<'a> {
    unit: &'a str,
    range: &'a TextRange,
    line: i64,
    source: Option<&'a str>,
}

fn validate_canonical_hit(
    package: &PackageIdentity,
    symbol: &Symbol,
    location: HitLocation<'_>,
    packages: Option<&HashSet<(String, String, String, String)>>,
    source_bytes_max: usize,
) -> Result<rift_protocol::identity::Registry, RiftError> {
    validate_hit_fields(package, symbol, location, packages, source_bytes_max)?;
    let invalid = || {
        failure::response_invalid(
            "validate_canonical_hit",
            "symbol.fqdn",
            "field failed validation",
            None,
        )
    };
    let id = symbol.fqdn.as_deref().ok_or_else(invalid)?;
    let identity = rift_protocol::identity::SymbolFqdn::parse(id).map_err(|source| {
        failure::response_source(
            "validate_canonical_hit",
            "symbol.fqdn",
            "field failed validation",
            None,
            source,
        )
    })?;
    let owner = domain::package_identity(package)
        .namespace()
        .map_err(|_| invalid())?;
    let language = rift_protocol::read::Language::from_identity_segment(&symbol.language)
        .map_err(|_| invalid())?;
    if !identity.matches_namespace(&owner) || identity.language() != language {
        return Err(invalid());
    }
    let registry_error = || {
        failure::response_invalid(
            "validate_canonical_hit",
            "registry",
            "field failed validation",
            None,
        )
    };
    let registry = symbol
        .registry
        .as_deref()
        .and_then(|value| rift_protocol::identity::Registry::parse(value).ok())
        .filter(|registry| owner.registry().as_ref() == Some(registry))
        .ok_or_else(registry_error)?;
    Ok(registry)
}

fn validate_hit_fields(
    package: &PackageIdentity,
    symbol: &Symbol,
    location: HitLocation<'_>,
    packages: Option<&HashSet<(String, String, String, String)>>,
    source_bytes_max: usize,
) -> Result<(), RiftError> {
    validate_package_identity(package).map_err(|source| {
        failure::response_source(
            "validate_hit_fields",
            "package",
            "field failed validation",
            None,
            source,
        )
    })?;
    if packages.is_some_and(|packages| !packages.contains(&package_key(package))) {
        return Err(failure::response_invalid(
            "validate_hit_fields",
            "package",
            "field failed validation",
            None,
        ));
    }
    if location.line < 1 || location.range.end < location.range.start {
        return Err(failure::response_invalid(
            "validate_hit_fields",
            "location",
            "field failed validation",
            None,
        ));
    }
    if location
        .source
        .is_some_and(|value| value.len() > source_bytes_max)
    {
        return Err(failure::response_invalid(
            "validate_hit_fields",
            "source",
            "field failed validation",
            None,
        ));
    }
    package_source_path(package, location.unit)?;
    let Some(origin) = symbol.origin.as_ref() else {
        return Err(failure::response_invalid(
            "validate_hit_fields",
            "origin",
            "field failed validation",
            None,
        ));
    };
    if origin.location != Some(SourceLocationKind::Dependency)
        || origin.package.as_ref() != Some(package)
    {
        return Err(failure::response_invalid(
            "validate_hit_fields",
            "origin",
            "field failed validation",
            None,
        ));
    }
    Ok(())
}

/// The package-relative path of `unit`, after its exact defining registry owner is validated.
fn package_source_path(package: &PackageIdentity, unit: &str) -> Result<String, RiftError> {
    let invalid = failure::response_invalid(
        "package_source_path",
        "source_identity",
        "field failed validation",
        None,
    );
    let unit = rift_core::SourceUnitId::parse(unit).map_err(|source| {
        failure::response_source(
            "package_source_path",
            "source_identity",
            "field failed validation",
            None,
            source,
        )
    })?;
    let owner = domain::package_identity(package)
        .namespace()
        .map_err(|source| {
            failure::response_source(
                "package_source_path",
                "source_identity",
                "field failed validation",
                None,
                source,
            )
        })?;
    if unit.source_owner() != Some(&owner.address_namespace()) {
        return Err(invalid);
    }
    Ok(unit.key().as_str().to_owned())
}

fn validate_ranked_qualified_name(name: &str) -> Result<(), RiftError> {
    if name.is_empty()
        || name.len() > rift_protocol::identity::SYMBOL_FQDN_BYTES_MAX
        || name.chars().any(char::is_control)
    {
        return Err(failure::response_invalid(
            "validate_search_page",
            "qualified_name",
            "field failed validation",
            None,
        ));
    }
    Ok(())
}

/// Checks a search hit's class against the request's identifiers. A hit reporting `unknown`
/// matches none of them; a hit claiming an identifier class
/// carries the best match `rift_ranking::identifier_match` gives it.
fn validate_search_match_class(
    request: &PackageSearchRequest,
    hit: &PackageSearchHit,
) -> Result<(), RiftError> {
    validate_ranked_qualified_name(&hit.qualified_name)?;
    let claimed = search_match_class(&hit.match_class)?;
    let expected = request
        .identifiers
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter_map(|candidate| {
            rift_ranking::identifier_match(candidate, &hit.symbol.name, &hit.qualified_name)
        })
        .min()
        .map(rift_ranking::IdentifierMatch::class);
    if expected != claimed {
        return Err(failure::response_invalid(
            "validate_search_match_class",
            "match_class",
            "field failed validation",
            None,
        ));
    }
    Ok(())
}

/// The identifier match class one search hit claims: `None` for `unknown`, which a hit
/// matching none of the requested identifiers reports, such as a declaration matched by
/// its body alone.
fn search_match_class(
    value: &IdentifierMatchClass,
) -> Result<Option<rift_ranking::IdentifierMatchClass>, RiftError> {
    match value {
        IdentifierMatchClass::Unknown => Ok(None),
        class => ranking_match_class(class).map(Some),
    }
}

fn ranking_match_class(
    value: &IdentifierMatchClass,
) -> Result<rift_ranking::IdentifierMatchClass, RiftError> {
    match value {
        IdentifierMatchClass::QualifiedExact => {
            Ok(rift_ranking::IdentifierMatchClass::QualifiedExact)
        }
        IdentifierMatchClass::NameExact => Ok(rift_ranking::IdentifierMatchClass::NameExact),
        IdentifierMatchClass::NamePrefix => Ok(rift_ranking::IdentifierMatchClass::NamePrefix),
        IdentifierMatchClass::Substring => Ok(rift_ranking::IdentifierMatchClass::Substring),
        IdentifierMatchClass::Unknown => Err(failure::response_invalid(
            "ranking_match_class",
            "match_class",
            "field failed validation",
            None,
        )),
    }
}

/// Refuses `value` naming `field` unless it holds 1 to `max` characters, the unit a
/// contract `maxLength` counts.
fn bounded_nonempty_characters(
    value: &str,
    max: usize,
    field: &'static str,
) -> Result<(), RiftError> {
    if within_characters(value, max) {
        Ok(())
    } else {
        Err(failure::request_invalid(
            "bounded_nonempty_characters",
            field,
            "field failed validation",
        ))
    }
}

/// Whether `value` holds 1 to `max` characters.
fn within_characters(value: &str, max: usize) -> bool {
    !value.is_empty() && value.chars().count() <= max
}

fn package_key(package: &PackageIdentity) -> (String, String, String, String) {
    (
        package.manager.clone(),
        package.registry.clone(),
        package.name.clone(),
        package.version.clone(),
    )
}

fn bounded_candidate_pool(capabilities: &Capabilities) -> usize {
    smaller_bound(capabilities.bounds.candidate_pool_max, CANDIDATE_POOL_MAX)
}

fn smaller_bound(value: i64, local: usize) -> usize {
    usize::try_from(value).map_or(local, |value| value.min(local))
}

fn positive_within(value: i64, local: usize) -> bool {
    value > 0 && usize::try_from(value).is_ok_and(|value| value <= local)
}

fn validate_assembled_revision(
    revisions: &mut Option<(String, String, Option<String>)>,
    analyzer_revision: &str,
    corpus_revision: &str,
    documentation_revision: Option<&str>,
) -> Result<(), RiftError> {
    match revisions {
        Some((analyzer, corpus, documentation))
            if analyzer != analyzer_revision
                || corpus != corpus_revision
                || documentation.as_deref() != documentation_revision =>
        {
            Err(failure::response_invalid(
                "validate_assembled_revision",
                "revision",
                "field failed validation",
                None,
            ))
        }
        Some(_) => Ok(()),
        None => {
            *revisions = Some((
                analyzer_revision.to_owned(),
                corpus_revision.to_owned(),
                documentation_revision.map(str::to_owned),
            ));
            Ok(())
        }
    }
}

fn extend_warnings(target: &mut Vec<Warning>, warnings: Vec<Warning>) {
    for warning in warnings {
        if target.len() == WARNINGS_MAX {
            return;
        }
        if !target.contains(&warning) {
            target.push(warning);
        }
    }
}

fn assembled_revisions(
    revisions: Option<(String, String, Option<String>)>,
) -> (String, String, Option<String>) {
    revisions.unwrap_or_default()
}

fn search_pages(
    items: Vec<PackageSearchItem>,
    warnings: Vec<Warning>,
    revisions: Option<(String, String, Option<String>)>,
    view: Option<rift_protocol::symbol_read::CapturedView>,
) -> Result<PackageSearchPages, RiftError> {
    let (analyzer_revision, corpus_revision, documentation_revision) =
        assembled_revisions(revisions);
    Ok(PackageSearchPages {
        items,
        warnings,
        analyzer_revision,
        corpus_revision,
        documentation_revision,
        view: view.ok_or_else(|| {
            failure::response_invalid("search_pages", "view", "captured view is absent", None)
        })?,
    })
}

fn search_hit_identity(hit: &PackageSearchItem) -> Result<String, RiftError> {
    match hit {
        PackageSearchItem::Search(hit) => {
            if let Some(id) = hit.symbol.fqdn.as_deref() {
                return rift_protocol::identity::SymbolFqdn::parse(id)
                    .map(|identity| identity.as_str().to_owned())
                    .map_err(|source| {
                        failure::response_source(
                            "search_hit_identity",
                            "symbol.fqdn",
                            "field failed validation",
                            None,
                            source,
                        )
                    });
            }
            serde_json::to_string(&(package_key(&hit.package), &hit.unit, &hit.symbol.name))
                .map_err(|source| {
                    failure::response_source(
                        "search_hit_identity",
                        "symbol.name",
                        "field failed validation",
                        None,
                        source,
                    )
                })
        }
        PackageSearchItem::Documentation(hit) => {
            let identity = rift_ranking::DocumentIdentity::for_documentation_block(
                &hit.documentation.block.identity,
            )
            .map_err(|source| {
                failure::response_source(
                    "search_hit_identity",
                    "documentation.identity",
                    "field failed validation",
                    None,
                    source,
                )
            })?;
            Ok(identity.as_str().to_owned())
        }
        PackageSearchItem::Symbol(hit) => {
            let candidate =
                PackageSearchCandidate::try_from(PackageSearchItem::Symbol(hit.clone()))?;
            Ok(candidate.identity.as_str().to_owned())
        }
    }
}

fn validate_config(config: &Config) -> Result<(), RiftError> {
    for (field, value) in [
        ("max_symbols", config.max_symbols),
        ("max_sources", config.max_sources),
        ("max_ids", config.max_ids),
        ("max_kinds", config.max_kinds),
        ("max_edges", config.max_edges),
        ("max_occurrences", config.max_occurrences),
    ] {
        if value == 0 {
            return Err(failure::configuration_invalid(field, "must be positive"));
        }
    }
    for (field, value, maximum) in [
        (
            "max_request",
            config.max_request,
            rift_protocol::configuration::GLOBAL_REQUEST_BYTES_MAX,
        ),
        (
            "max_response",
            config.max_response,
            rift_protocol::configuration::GLOBAL_RESPONSE_BYTES_MAX,
        ),
        (
            "max_source",
            config.max_source,
            rift_protocol::configuration::GLOBAL_SOURCE_BYTES_MAX,
        ),
    ] {
        if value == 0 || u64::try_from(value).map_or(true, |value| value > maximum) {
            return Err(failure::configuration_invalid(
                field,
                "outside configured bounds",
            ));
        }
    }
    if !(Duration::from_millis(100)..=Duration::from_secs(30)).contains(&config.connect_timeout) {
        return Err(failure::configuration_invalid(
            "connect_timeout",
            "outside configured bounds",
        ));
    }
    if !(Duration::from_secs(1)..=Duration::from_mins(5)).contains(&config.request_timeout) {
        return Err(failure::configuration_invalid(
            "request_timeout",
            "outside configured bounds",
        ));
    }
    if !(ATTEMPTS_MIN..=ATTEMPTS_MAX).contains(&config.attempts) {
        return Err(failure::configuration_invalid(
            "attempts",
            "outside configured bounds",
        ));
    }
    if !(1..=32).contains(&config.max_in_flight) {
        return Err(failure::configuration_invalid(
            "max_in_flight",
            "outside configured bounds",
        ));
    }
    if !(Duration::from_mins(1)..=Duration::from_hours(24)).contains(&config.capabilities_ttl) {
        return Err(failure::configuration_invalid(
            "capabilities_ttl",
            "outside configured bounds",
        ));
    }
    if !(Duration::from_secs(1)..=Duration::from_hours(1)).contains(&config.failure_ttl) {
        return Err(failure::configuration_invalid(
            "failure_ttl",
            "outside configured bounds",
        ));
    }
    if config.token_env.is_empty()
        || config
            .token_env
            .bytes()
            .any(|byte| !(byte == b'_' || byte.is_ascii_alphanumeric()))
    {
        return Err(failure::configuration_invalid(
            "token_env",
            "token environment variable name is invalid",
        ));
    }
    Ok(())
}

fn validate_endpoint(value: &str) -> Result<Url, RiftError> {
    let endpoint = Url::parse(value).map_err(|error| {
        failure::configuration_source(
            "endpoint",
            "endpoint must be an absolute base URL without user information, query, fragment, or trailing slash",
            error,
        )
    })?;
    if endpoint.cannot_be_a_base()
        || endpoint.username() != ""
        || endpoint.password().is_some()
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
        || endpoint.path().ends_with('/')
        || endpoint.host_str().is_none()
    {
        return Err(failure::configuration_invalid(
            "endpoint",
            "endpoint must be an absolute base URL without user information, query, fragment, or trailing slash",
        ));
    }
    if endpoint.scheme() != "https"
        && !(endpoint.scheme() == "http" && endpoint.host_str().is_some_and(is_loopback))
    {
        return Err(failure::configuration_invalid(
            "endpoint",
            "endpoint must use HTTPS except for loopback HTTP",
        ));
    }
    Ok(endpoint)
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn read_token(name: &str) -> Result<Option<String>, RiftError> {
    match std::env::var(name) {
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(failure::configuration_invalid(
            "token",
            "token cannot form a bounded authorization header",
        )),
        Ok(value) => Ok(Some(value)),
    }
}

fn validate_token(value: String) -> Result<String, RiftError> {
    if value.is_empty()
        || value.len() > 8 * 1024
        || value
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(failure::configuration_invalid(
            "token",
            "token cannot form a bounded authorization header",
        ));
    }
    Ok(value)
}

fn make_url(endpoint: &Url, path: &str) -> Url {
    let mut url = endpoint.clone();
    url.set_path(&format!("{}{}", endpoint.path(), path));
    url
}

fn serialize_body<T: Serialize>(
    value: &T,
    request_body_bytes_max: usize,
) -> Result<Vec<u8>, RiftError> {
    let body = serde_json::to_vec(value).map_err(|error| {
        failure::request_invalid_source(
            "serialize_body",
            "body",
            "JSON serialization failed",
            error,
        )
    })?;
    if body.len() > request_body_bytes_max {
        return Err(failure::body_limit(
            "serialize_body",
            "request",
            body.len(),
            request_body_bytes_max,
        ));
    }
    Ok(body)
}

fn validate_body_for_capabilities(
    body: &[u8],
    capabilities: &Capabilities,
    request_body_bytes_max: usize,
) -> Result<(), RiftError> {
    let maximum = smaller_bound(
        capabilities.bounds.request_body_bytes_max,
        request_body_bytes_max,
    );
    if body.len() > maximum {
        return Err(failure::body_limit(
            "validate_body_for_capabilities",
            "request",
            body.len(),
            maximum,
        ));
    }
    Ok(())
}

fn header_text(
    headers: &HeaderMap,
    name: impl reqwest::header::AsHeaderName,
    field: &'static str,
) -> Result<Option<String>, RiftError> {
    let value = headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if value
        .as_ref()
        .is_some_and(|value| value.len() > RESPONSE_HEADER_BYTES_MAX)
    {
        return Err(failure::response_invalid(
            "header_text",
            field,
            "field failed validation",
            None,
        ));
    }
    Ok(value)
}
fn is_media(meta: &ResponseMeta, expected: &str) -> bool {
    meta.content_type
        .as_deref()
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(expected))
}
fn terminal_read_outcome(operation: contract::Endpoint, response: &RawResponse) -> bool {
    if response.status != StatusCode::SERVICE_UNAVAILABLE {
        return false;
    }
    if is_media(&response.meta, "application/json") {
        return operation == contract::Endpoint::Search
            && serde_json::from_slice::<rift_protocol::search_read::SearchUnavailable>(
                &response.body,
            )
            .is_ok();
    }
    is_media(&response.meta, "application/problem+json")
        && serde_json::from_slice::<ProblemDetails>(&response.body).is_ok_and(|problem| {
            failure::readiness_problem(&problem)
                || failure::unsupported_operation(
                    operation.operation_id(),
                    &response.meta,
                    Some(&problem),
                )
        })
}

fn should_retry(status: StatusCode, attempt: u32, attempts: u32) -> bool {
    attempt < attempts
        && (status == StatusCode::TOO_MANY_REQUESTS
            || status == StatusCode::SERVICE_UNAVAILABLE
            || (status == StatusCode::GATEWAY_TIMEOUT && attempt == 1))
}
fn retry_delay(meta: &ResponseMeta) -> Option<Duration> {
    meta.retry_after
        .as_deref()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_secs)
        .filter(|delay| *delay <= Duration::from_hours(1))
}
fn bounded_capabilities_ttl(config: &Config, meta: &ResponseMeta) -> Duration {
    let server = meta.cache_control.as_deref().and_then(parse_max_age);
    server.map_or(config.capabilities_ttl, |value| {
        value.min(config.capabilities_ttl)
    })
}
fn parse_max_age(value: &str) -> Option<Duration> {
    value.split(',').find_map(|part| {
        part.trim()
            .strip_prefix("max-age=")?
            .parse::<u64>()
            .ok()
            .map(Duration::from_secs)
    })
}
fn active_response_body_bytes_max(
    capabilities: &Capabilities,
    response_body_bytes_max: usize,
) -> usize {
    smaller_bound(
        capabilities.bounds.response_body_bytes_max,
        response_body_bytes_max,
    )
}

#[cfg(test)]
mod tests;

fn validate_numbered_page(max_results: i64, page: u64) -> Result<(), RiftError> {
    if page == 0 {
        return Err(failure::request_invalid(
            "validate_page",
            "page",
            "expected an integer of at least 1",
        ));
    }
    if !(PAGE_LIMIT_MIN..=PAGE_LIMIT_MAX).contains(&max_results) {
        return Err(failure::request_invalid(
            "validate_page",
            "max_results",
            "field failed validation",
        ));
    }
    Ok(())
}

fn validate_pagination(
    pagination: &rift_protocol::read::Pagination,
    max_results: u64,
    page: u64,
    count: usize,
) -> Result<(), RiftError> {
    let expected = rift_protocol::read::Pagination::new(page, max_results, pagination.total);
    let remaining = pagination.total.saturating_sub(expected.offset() as u64);
    if pagination != &expected || count as u64 != remaining.min(max_results) {
        return Err(failure::response_invalid(
            "validate_page",
            "pagination",
            "field failed validation",
            None,
        ));
    }
    Ok(())
}
