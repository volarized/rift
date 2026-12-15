//! Exact logical symbol reads and their declaration projections.

mod candidates;
pub use candidates::{
    CandidateSymbol, SymbolBinding, SymbolCandidate, SymbolCandidatesParams,
    SymbolCandidatesResult, SymbolSource, SymbolSourceInclude,
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    documentation::DocumentationContext,
    identity::{Registry, SymbolAddress},
    read::{
        PAGE_LIMIT_MAX, ProjectPath, ReadWarning, SourceAddress, Symbol, SymbolHistory,
        SymbolInclude, SymbolOrigin, TextRange,
    },
    revision::Revision,
};

/// A service-issued key for one immutable view in one serving context.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct CapturedViewId(String);

impl JsonSchema for CapturedViewId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "CapturedViewId".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": 3,
            "maxLength": 4096,
            "pattern": "^(?:[0-9a-f]{64}|[A-Za-z0-9_-]+\\.[A-Za-z0-9_-]+)$",
            "description": "A service-issued key for one immutable view in one serving context."
        })
    }
}

impl get_size2::GetSize for CapturedViewId {
    fn get_size(&self) -> usize {
        std::mem::size_of::<Self>().saturating_add(get_size2::GetSize::get_heap_size(self))
    }

    fn get_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        let (heap, tracker) = get_size2::GetSize::get_heap_size_with_tracker(self, tracker);
        (std::mem::size_of::<Self>().saturating_add(heap), tracker)
    }

    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        get_size2::GetSize::get_heap_size_with_tracker(&self.0, tracker)
    }
}

impl CapturedViewId {
    /// Accepts a complete local digest or an opaque service-issued view key.
    ///
    /// # Errors
    /// Returns an error for a malformed or oversized view key.
    pub fn parse(value: &str) -> Result<Self, rift_error::RiftError> {
        let bounded = value.len() <= 4096;
        let digest = bounded
            && value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        let opaque = bounded
            && value.split_once('.').is_some_and(|(claims, signature)| {
                [claims, signature].iter().all(|component| {
                    !component.is_empty()
                        && component
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                })
            });
        if value.len() > 4096 || (!digest && !opaque) {
            return rift_error::errors::server::read_invalid()
                .field("view")
                .violation("invalid captured view; supply the complete view key returned by a read")
                .fail();
        }
        Ok(Self(value.to_owned()))
    }

    /// The complete context-bound view key.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CapturedViewId {
    type Error = rift_error::RiftError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<CapturedViewId> for String {
    fn from(value: CapturedViewId) -> Self {
        value.0
    }
}

/// The immutable serving view and the expiry promised by its namespace.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedView {
    /// Selects the same workspace, namespace, applicability and accepted index revision.
    pub id: CapturedViewId,
    /// RFC 3339 expiry. The service retains the view's required facts until this time.
    #[schemars(extend("format" = "date-time"))]
    pub expires_at: String,
}

/// Reads one exact logical symbol obtained from discovery or another read.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.4"))]
#[schemars(extend("examples" = [
    {
        "fqdn": "rift://symbol/rust/app/parser#parse",
        "include": {
            "documentation": true
        }
    }
]))]
pub struct ExactSymbolParams {
    /// Source owner selected for this read. Omitted selects the served project.
    #[serde(default)]
    pub context: crate::identity::SymbolNamespace,

    /// Canonical symbol address.
    pub fqdn: SymbolAddress,
    /// Selects the defining registry of a package symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<Registry>,
    /// Requested projections. Omitted requests none. A declaration's source is read by
    /// its source address.
    #[serde(default, skip_serializing_if = "SymbolInclude::is_empty")]
    pub include: SymbolInclude,
    /// The revision to read. A git revision reads that commit of a project, a tree
    /// revision reads the served working tree, and a release revision selects the release
    /// of a package or runtime `fqdn`'s namespace. Omitted reads the served working tree, or for
    /// a package the version the workspace's dependencies pin, else the newest collected
    /// release. The server refuses a tree revision once the index serves another tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    /// Results per page, at most 10,000.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = SYMBOL_MAX_RESULTS))]
    pub max_results: u64,
    /// The 1-based page to read.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
}

/// Reads one exact logical symbol, or each of a list, by canonical address at one revision:
/// the request `/v1/symbols` answers.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.109"))]
#[schemars(extend("examples" = [
    {
        "fqdn": "rift://symbol/rust/itoa#Buffer",
        "registry": "crates.io",
        "revision": "rift://revision/cargo/itoa@1.0.18"
    },
    {
        "fqdn": [
            "rift://symbol/rust/itoa#Buffer",
            "rift://symbol/rust/itoa#Integer"
        ],
        "registry": "crates.io",
        "revision": "rift://revision/cargo/itoa@1.0.18"
    }
]))]
pub struct ExactSymbolsParams {
    /// Source owner selected for this read. Omitted selects the served project.
    #[serde(default)]
    pub context: crate::identity::SymbolNamespace,

    /// Canonical symbol address, or a list of distinct addresses. The answer holds one entry
    /// per address, in request order.
    pub fqdn: SymbolFqdns,
    /// Selects the defining registry of each package symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<Registry>,
    /// Requested projections. Omitted requests none.
    #[serde(default, skip_serializing_if = "SymbolInclude::is_empty")]
    pub include: SymbolInclude,
    /// The release to read, of the namespace of every `fqdn`. Omitted reads each symbol at the newest
    /// collected release of its namespace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<Revision>,
    /// Declarations per page of each entry, at most 10,000.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = SYMBOL_MAX_RESULTS))]
    pub max_results: u64,
    /// The 1-based page of each entry's declarations.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
}

impl ExactSymbolsParams {
    /// The read of the one symbol `fqdn` of this request.
    #[must_use]
    pub fn exact(&self, fqdn: &SymbolAddress) -> ExactSymbolParams {
        ExactSymbolParams {
            context: self.context.clone(),
            fqdn: fqdn.clone(),
            registry: self.registry.clone(),
            include: self.include,
            revision: self.revision.clone(),
            max_results: self.max_results,
            page: self.page,
        }
    }
}

impl From<ExactSymbolParams> for ExactSymbolsParams {
    fn from(request: ExactSymbolParams) -> Self {
        Self {
            context: request.context,
            fqdn: SymbolFqdns::one(request.fqdn),
            registry: request.registry,
            include: request.include,
            revision: request.revision,
            max_results: request.max_results,
            page: request.page,
        }
    }
}

/// One exact answer per requested address, in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExactSymbolsResult {
    /// The answer for each requested address, in request order.
    #[schemars(length(min = 1, max = SYMBOL_FQDNS_MAX))]
    pub symbols: Vec<ExactSymbolResult>,
}

/// Most symbol FQDNs one request names.
pub const SYMBOL_FQDNS_MAX: usize = 100;

/// Why a list of symbol FQDNs is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SymbolFqdnsViolation {
    /// The list names no symbol FQDN.
    Empty,
    /// The list names more than [`SYMBOL_FQDNS_MAX`] symbol FQDNs.
    TooMany,
    /// The list names one symbol FQDN twice.
    Repeated,
}

impl std::fmt::Display for SymbolFqdnsViolation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("a symbol list names at least one symbol FQDN"),
            Self::TooMany => write!(
                formatter,
                "a symbol list names at most {SYMBOL_FQDNS_MAX} symbol FQDNs"
            ),
            Self::Repeated => formatter.write_str("a symbol list names each symbol FQDN once"),
        }
    }
}

impl std::error::Error for SymbolFqdnsViolation {}

/// One symbol FQDN or a list of distinct symbol FQDNs, at most [`SYMBOL_FQDNS_MAX`]. A single FQDN
/// and a one-element list name the same request; it serializes as the single FQDN.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymbolFqdns(Vec<SymbolAddress>);

impl SymbolFqdns {
    /// Selects one symbol.
    #[must_use]
    pub fn one(fqdn: SymbolAddress) -> Self {
        Self(vec![fqdn])
    }

    /// Selects every FQDN of `fqdns`, in order.
    ///
    /// # Errors
    ///
    /// Returns the [`SymbolFqdnsViolation`] `fqdns` breaks.
    pub fn new(fqdns: Vec<SymbolAddress>) -> Result<Self, SymbolFqdnsViolation> {
        if fqdns.is_empty() {
            return Err(SymbolFqdnsViolation::Empty);
        }
        if fqdns.len() > SYMBOL_FQDNS_MAX {
            return Err(SymbolFqdnsViolation::TooMany);
        }
        let distinct = fqdns.iter().collect::<std::collections::BTreeSet<_>>();
        if distinct.len() != fqdns.len() {
            return Err(SymbolFqdnsViolation::Repeated);
        }
        Ok(Self(fqdns))
    }

    /// The selected FQDNs in request order.
    #[must_use]
    pub fn as_slice(&self) -> &[SymbolAddress] {
        &self.0
    }

    /// The selected FQDNs in request order.
    pub fn iter(&self) -> std::slice::Iter<'_, SymbolAddress> {
        self.0.iter()
    }
}

impl<'a> IntoIterator for &'a SymbolFqdns {
    type Item = &'a SymbolAddress;
    type IntoIter = std::slice::Iter<'a, SymbolAddress>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl Serialize for SymbolFqdns {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => one.serialize(serializer),
            many => many.serialize(serializer),
        }
    }
}

/// One canonical symbol FQDN inside a list.
struct ListedSymbolAddress(SymbolAddress);

impl<'de> Deserialize<'de> for ListedSymbolAddress {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = ListedSymbolAddress;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a symbol FQDN")
            }

            fn visit_str<E: serde::de::Error>(self, fqdn: &str) -> Result<ListedSymbolAddress, E> {
                SymbolAddress::parse(fqdn)
                    .map(ListedSymbolAddress)
                    .map_err(E::custom)
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

impl<'de> Deserialize<'de> for SymbolFqdns {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = SymbolFqdns;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a symbol FQDN or a list of distinct symbol FQDNs")
            }

            fn visit_str<E: serde::de::Error>(self, fqdn: &str) -> Result<SymbolFqdns, E> {
                SymbolAddress::parse(fqdn)
                    .map(SymbolFqdns::one)
                    .map_err(E::custom)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut listed: A,
            ) -> Result<SymbolFqdns, A::Error> {
                let mut fqdns = Vec::new();
                while let Some(ListedSymbolAddress(fqdn)) = listed.next_element()? {
                    if fqdns.len() == SYMBOL_FQDNS_MAX {
                        return Err(serde::de::Error::custom(SymbolFqdnsViolation::TooMany));
                    }
                    fqdns.push(fqdn);
                }
                SymbolFqdns::new(fqdns).map_err(serde::de::Error::custom)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl JsonSchema for SymbolFqdns {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SymbolFqdns".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let fqdn = generator.subschema_for::<SymbolAddress>();
        schemars::json_schema!({
            "oneOf": [
                fqdn,
                {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": SYMBOL_FQDNS_MAX,
                    "uniqueItems": true,
                    "items": fqdn
                }
            ]
        })
    }
}

/// Most declarations returned in one exact symbol page.
pub const SYMBOL_MAX_RESULTS: u64 = 10_000;
fn default_max_results() -> u64 {
    crate::read::MAX_RESULTS_DEFAULT
}
fn default_page() -> u64 {
    crate::read::PAGE_DEFAULT
}

/// One contribution of a logical symbol, at the answer's revision.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolContribution {
    /// Contextual owner and source kind of this declaration's source.
    pub origin: SymbolOrigin,
    /// Repository-relative path. Exactly one of `path` and `unit` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<ProjectPath>,
    /// Released source unit. Exactly one of `path` and `unit` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<SourceAddress>,
    /// The declaration's complete byte range in its source.
    pub range: TextRange,
    /// One-based line where this declaration begins.
    #[schemars(range(min = 1_u64))]
    pub line: u64,
    /// Entries in the result symbol's signature array supplied by this declaration.
    pub signature_indices: Vec<u64>,
    /// Entries in the result symbol's type array supplied by this declaration.
    pub type_indices: Vec<u64>,
    /// Entries in the result symbol's documentation array supplied by this declaration.
    pub documentation_indices: Vec<u64>,
}

impl SymbolContribution {
    /// The contribution's unit and byte range, at the answer's revision.
    #[must_use]
    pub fn span(&self) -> Option<crate::read::SourceUnitSpan> {
        let unit = match (&self.path, &self.unit) {
            (Some(path), None) => SourceAddress::local_file(path.0.clone()).ok()?,
            (None, Some(unit)) => unit.clone(),
            _ => return None,
        };
        Some(crate::read::SourceUnitSpan {
            unit,
            range: self.range.clone(),
        })
    }

    /// Checks location and projection references against their one owning symbol.
    #[must_use]
    pub fn is_valid_for(&self, symbol: &Symbol) -> bool {
        self.path.is_some() != self.unit.is_some()
            && self.range.start <= self.range.end
            && self.line > 0
            && indices_fit(&self.signature_indices, symbol.signatures.len())
            && indices_fit(&self.type_indices, symbol.types.len())
            && indices_fit(&self.documentation_indices, symbol.documentation.len())
    }
}

fn indices_fit(indices: &[u64], length: usize) -> bool {
    indices.windows(2).all(|pair| pair[0] < pair[1])
        && indices
            .iter()
            .all(|index| usize::try_from(*index).is_ok_and(|index| index < length))
}

/// The structural parts compared when an alternative was selected.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolMatchContext {
    /// Defining package, runtime or local scope.
    Namespace,
    /// Language and dialect.
    Language,
    /// Semantic module path.
    Module,
    /// Owning container path.
    Container,
    /// Callable dispatch form.
    Form,
    /// Terminal declared name.
    Name,
    /// Exact release of the same namespace.
    Version,
}

/// An actual object proposed after a valid exact miss.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolAlternative {
    /// The candidate's actual canonical identity, including its namespace and version.
    pub fqdn: SymbolAddress,
    /// Defining registry of a package alternative.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<crate::identity::Registry>,
    /// The candidate's displayed name.
    #[schemars(length(max = 4096))]
    pub name: String,
    /// Structural comparisons that explain this candidate.
    pub match_context: Vec<SymbolMatchContext>,
}

/// Definite absence after a complete exact selection, with bounded alternatives.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolNotFound {
    /// The valid exact identity requested by the caller.
    pub fqdn: SymbolAddress,
    /// Actual structural candidates, never substitutions for the requested object.
    #[schemars(length(max = 3))]
    pub alternatives: Vec<SymbolAlternative>,
    /// Unfinished candidate work, when the complete nearest set could not be proved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 4096))]
    pub detail: Option<String>,
}

/// Why an exact selection cannot establish presence or definite absence.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolUnavailableReason {
    /// The selected release has no accepted publication.
    ExactRelease,
    /// The selected index is preparing.
    IndexPreparing,
    /// The serving read failed.
    ReadFailed,
    /// The publication failed validation.
    CorruptPublication,
    /// The selected read has no answer.
    NoResultsFound,
    /// The requested captured view expired or was explicitly removed.
    ViewExpired,
    /// The captured view belongs to another workspace or scope mapping.
    ViewContext,
    /// The selected candidate set or projected response exceeds its advertised bound.
    ResultBound,
    /// Source and complete binding selectors do not establish one applicable selection.
    Selection,
}

/// Exactly one logical object, definite absence, or explicit selection unavailability.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(extend("examples" = [
    {
        "outcome": "unavailable",
        "fqdn": "rift://symbol/rust/app/parser#parse",
        "reason": "no_results_found"
    }
]))]
pub enum ExactSymbolResult {
    /// The exact identity was established, even when it has no source declarations.
    Found {
        /// One logical symbol. Its established `fqdn` is required by read validation.
        symbol: Box<Symbol>,
        /// The revision this answer was read at: a commit, a release, or a working tree.
        revision: Revision,
        /// Declaration bindings in deterministic source order.
        #[schemars(length(max = PAGE_LIMIT_MAX))]
        declarations: Vec<SymbolContribution>,
        /// The requested page and complete declaration count.
        pagination: crate::read::Pagination,
        /// Requested timeline for the logical symbol.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        history: Option<SymbolHistory>,
        /// Requested bounded documentation context.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        documentation: Option<DocumentationContext>,
        /// Projection cuts and other typed read warnings.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<ReadWarning>,
    },
    /// The valid identity is absent from the completely searched exact selection.
    Missing {
        /// Definite exact miss and its actual structural candidates.
        symbol_not_found: SymbolNotFound,
        /// The revision this answer was read at: a commit, a release, or a working tree.
        revision: Revision,
        /// The origin searched for this package symbol.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin: Option<crate::identity::ReleaseOrigin>,
        /// Warnings, including incomplete candidate work.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<ReadWarning>,
    },
    /// The exact selection cannot establish presence or absence.
    Unavailable {
        /// The requested exact canonical identity.
        fqdn: SymbolAddress,
        /// The revision the read selected, when it established one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<Revision>,
        /// The typed cause of unavailability.
        reason: SymbolUnavailableReason,
        /// Details and available partial-read warnings.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<ReadWarning>,
    },
}

impl ExactSymbolResult {
    /// The revision this answer reports, absent only from an unavailable read that
    /// established none.
    #[must_use]
    pub const fn revision(&self) -> Option<&Revision> {
        match self {
            Self::Found { revision, .. } | Self::Missing { revision, .. } => Some(revision),
            Self::Unavailable { revision, .. } => revision.as_ref(),
        }
    }

    /// Checks exact identity, revision, declaration associations, and the attached history at a
    /// serving boundary.
    #[must_use]
    pub fn is_valid_for(&self, requested: &SymbolAddress) -> bool {
        self.is_valid_for_selection(
            requested,
            None,
            self.revision().and_then(Revision::owner).as_ref(),
        )
    }

    /// Checks an exact answer against its requested address and defining registry.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &ExactSymbolParams) -> bool {
        let context_registry = request.context.registry();
        if request.context.validate().is_err()
            || request
                .registry
                .as_ref()
                .is_some_and(|registry| context_registry.as_ref() != Some(registry))
            || request
                .revision
                .as_ref()
                .zip(self.revision())
                .is_some_and(|(requested, answered)| requested != answered)
        {
            return false;
        }
        self.is_valid_for_selection(
            &request.fqdn,
            request.registry.as_ref().or(context_registry.as_ref()),
            Some(&request.context.address_namespace()),
        )
    }

    fn is_valid_for_selection(
        &self,
        requested: &SymbolAddress,
        registry: Option<&Registry>,
        context: Option<&crate::identity::SymbolAddressNamespace>,
    ) -> bool {
        let answered = self
            .revision()
            .is_none_or(|revision| context.is_none_or(|context| revision.answers_for(context)));
        let package = context.is_some_and(crate::identity::SymbolNamespace::is_package);
        let selector_valid = package || registry.is_none();
        answered
            && selector_valid
            && match self {
                Self::Found {
                    symbol,
                    declarations,
                    history,
                    ..
                } => {
                    symbol.fqdn.as_ref() == Some(requested)
                        && registry
                            .is_none_or(|registry| symbol.registry.as_ref() == Some(registry))
                        && history.as_ref().is_none_or(|history| {
                            history.is_valid_for(requested)
                                && context.is_none_or(|owner| history.is_valid_in(requested, owner))
                        })
                        && requested.language() == symbol.language
                        && u64::try_from(declarations.len())
                            .is_ok_and(|length| length <= PAGE_LIMIT_MAX)
                        && declarations
                            .iter()
                            .all(|declaration| declaration.is_valid_for(symbol))
                }
                Self::Missing {
                    symbol_not_found,
                    origin,
                    ..
                } => {
                    crate::identity::ReleaseOrigin::valid_selection(
                        package,
                        origin.as_ref(),
                        registry,
                    ) && symbol_not_found.fqdn == *requested
                        && symbol_not_found.alternatives.len() <= 3
                }
                Self::Unavailable { fqdn, .. } => fqdn == requested,
            }
    }
}

#[cfg(test)]
mod tests;
