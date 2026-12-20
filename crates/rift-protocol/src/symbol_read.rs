//! Symbol candidate reads and their declaration projections.

mod candidates;
pub use candidates::{
    CandidateSymbol, SYMBOL_CLOSEST_MAX, SymbolBinding, SymbolCandidate, SymbolCandidatesParams,
    SymbolCandidatesResult, SymbolLibrary, SymbolSource, SymbolSourceInclude, check_page,
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    identity::SymbolAddress,
    read::{ProjectPath, SourceAddress, Symbol, SymbolOrigin, TextRange},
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
            "pattern": "^[A-Za-z0-9_-]+\\.[A-Za-z0-9_-]+$",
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
    /// Accepts a complete opaque service-issued view key.
    ///
    /// # Errors
    /// Returns an error for a malformed or oversized view key.
    pub fn parse(value: &str) -> Result<Self, rift_error::RiftError> {
        let bounded = value.len() <= 4096;
        let opaque = bounded
            && value.split_once('.').is_some_and(|(claims, signature)| {
                [claims, signature].iter().all(|component| {
                    !component.is_empty()
                        && component
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                })
            });
        if !opaque {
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

/// Why an exact selection cannot establish presence or definite absence.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize, strum::AsRefStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum SymbolUnavailableReason {
    /// The selected release has no accepted publication.
    ExactRelease,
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

/// Facts used to describe a failed read, kept separate for each failure reason.
pub struct SymbolReadErrorContext<'a> {
    /// What the read attempted.
    pub detail: &'a str,
    /// Request argument to lower when the result exceeds its bound; `None` when no argument
    /// controls the bound.
    pub argument: Option<&'a str>,
    /// Release the read selected: a package or runtime release, a repository revision, or
    /// [`SERVED_WORKSPACE`] when no selector names one.
    pub release: String,
    /// Source and, when named, symbol selected by the request.
    pub selection: Option<(&'a SourceAddress, Option<&'a SymbolAddress>)>,
    /// Captured view selected by the request.
    pub view: Option<&'a str>,
}

impl<'a> SymbolReadErrorContext<'a> {
    /// Starts with the read's detail; no request argument bounds its result and the read
    /// selects the served workspace.
    #[must_use]
    pub fn new(detail: &'a str) -> Self {
        Self {
            detail,
            argument: None,
            release: SERVED_WORKSPACE.to_owned(),
            selection: None,
            view: None,
        }
    }

    /// Names the request argument that bounds the read's result.
    #[must_use]
    pub const fn bounded_by(mut self, argument: &'a str) -> Self {
        self.argument = Some(argument);
        self
    }

    /// Uses the symbol request's release, source and symbol in a failed read.
    #[must_use]
    pub fn symbol(request: &'a SymbolCandidatesParams) -> Self {
        Self {
            release: request.revision.as_ref().map_or_else(
                || {
                    request
                        .source
                        .as_ref()
                        .map_or_else(|| SERVED_WORKSPACE.to_owned(), source_release)
                },
                ToString::to_string,
            ),
            selection: request
                .source
                .as_ref()
                .map(|source| (source, Some(&request.fqdn))),
            ..Self::new(request.fqdn.as_str()).bounded_by("max_results")
        }
    }

    /// Uses the source and symbol of one flow endpoint in a failed read.
    #[must_use]
    pub fn endpoint(endpoint: &'a crate::mcp_flows::FlowEndpoint) -> Self {
        use crate::mcp_flows::FlowEndpoint;
        match endpoint {
            FlowEndpoint::Symbol(symbol) => Self::new(symbol.as_str()),
            FlowEndpoint::Source(source) => Self {
                release: source_release(source),
                selection: Some((source, None)),
                ..Self::new(source.as_str())
            },
            FlowEndpoint::Selection(selected) => Self {
                release: selected
                    .source
                    .as_ref()
                    .map_or_else(|| SERVED_WORKSPACE.to_owned(), source_release),
                selection: selected
                    .source
                    .as_ref()
                    .map(|source| (source, Some(&selected.fqdn))),
                ..Self::new(selected.fqdn.as_str())
            },
        }
    }
}

/// The release a read names when no selector names one: the served workspace.
pub const SERVED_WORKSPACE: &str = "local";

/// The release a source selects: its namespace, then its package or runtime, then its
/// `revision` selector, as `cargo app@1.0.0` or `local@1f2080e4`.
fn source_release(source: &SourceAddress) -> String {
    let mut release = source.namespace().as_str().to_owned();
    if let Some(owner) = source
        .selector("package")
        .or_else(|| source.selector("runtime"))
    {
        release.push(' ');
        release.push_str(owner);
    }
    if let Some(revision) = source.selector("revision") {
        release.push('@');
        release.push_str(revision);
    }
    release
}

impl SymbolUnavailableReason {
    /// Converts a failed read into an error using the facts for its failure reason.
    #[must_use]
    pub fn read_error(
        self,
        operation: &str,
        context: &SymbolReadErrorContext<'_>,
    ) -> rift_error::RiftError {
        use rift_error::errors::server;
        match self {
            Self::NoResultsFound => server::read_no_results()
                .operation(operation)
                .detail(context.detail)
                .error(),
            Self::Selection => server::read_selection()
                .operation(operation)
                .detail(context.selection.map_or_else(
                    || format!("selection {}", context.detail),
                    |(source, symbol)| match symbol {
                        Some(symbol) => format!("source {source}, symbol {symbol}"),
                        None => format!("source {source}"),
                    },
                ))
                .error(),
            Self::ResultBound => match context.argument {
                Some(argument) => server::read_result_bound()
                    .operation(operation)
                    .argument(argument)
                    .error(),
                None => server::read_internal_bound()
                    .operation(operation)
                    .detail(context.detail)
                    .error(),
            },
            Self::ExactRelease => server::read_exact_release()
                .operation(operation)
                .release(&context.release)
                .error(),
            Self::CorruptPublication => server::read_corrupt_publication()
                .operation(operation)
                .detail(context.detail)
                .error(),
            Self::ReadFailed => server::read_unavailable()
                .operation(operation)
                .detail(context.detail)
                .error(),
            Self::ViewExpired | Self::ViewContext => match context.view {
                None => Self::Selection.read_error(operation, context),
                Some(view) if self == Self::ViewExpired => server::search_view_expired()
                    .operation(operation)
                    .view(view)
                    .error(),
                Some(view) => server::search_view_context()
                    .operation(operation)
                    .view(view)
                    .error(),
            },
        }
    }
}

#[cfg(test)]
mod tests;
