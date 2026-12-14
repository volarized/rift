//! Symbol candidate reads and their declaration projections.

mod candidates;
pub use candidates::{
    CandidateSymbol, SymbolBinding, SymbolCandidate, SymbolCandidatesParams,
    SymbolCandidatesResult, SymbolSource, SymbolSourceInclude,
};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    identity::SymbolFqdn,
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
pub struct SymbolList<A>(Vec<A>);

/// Owner-qualified symbol FQDNs one edge or syntax request names.
pub type SymbolFqdns = SymbolList<SymbolFqdn>;

/// Public symbol addresses one candidate request names.
pub type SymbolAddresses = SymbolList<crate::identity::SymbolAddress>;

impl<A: Ord> SymbolList<A> {
    /// Selects one symbol.
    #[must_use]
    pub fn one(fqdn: A) -> Self {
        Self(vec![fqdn])
    }

    /// Selects every FQDN of `fqdns`, in order.
    ///
    /// # Errors
    ///
    /// Returns the [`SymbolFqdnsViolation`] `fqdns` breaks.
    pub fn new(fqdns: Vec<A>) -> Result<Self, SymbolFqdnsViolation> {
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
    pub fn as_slice(&self) -> &[A] {
        &self.0
    }

    /// The selected FQDNs in request order.
    pub fn iter(&self) -> std::slice::Iter<'_, A> {
        self.0.iter()
    }
}

impl<'a, A> IntoIterator for &'a SymbolList<A> {
    type Item = &'a A;
    type IntoIter = std::slice::Iter<'a, A>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<A: Serialize> Serialize for SymbolList<A> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => one.serialize(serializer),
            many => many.serialize(serializer),
        }
    }
}

/// One symbol inside a list.
struct Listed<A>(A);

impl<'de, A: Deserialize<'de>> Deserialize<'de> for Listed<A> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor<A>(std::marker::PhantomData<A>);
        impl<'de, A: Deserialize<'de>> serde::de::Visitor<'de> for Visitor<A> {
            type Value = Listed<A>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a symbol FQDN")
            }

            fn visit_str<E: serde::de::Error>(self, fqdn: &str) -> Result<Listed<A>, E> {
                A::deserialize(serde::de::value::StrDeserializer::<E>::new(fqdn)).map(Listed)
            }
        }
        deserializer.deserialize_str(Visitor(std::marker::PhantomData))
    }
}

impl<'de, A: Ord + Deserialize<'de>> Deserialize<'de> for SymbolList<A> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor<A>(std::marker::PhantomData<A>);
        impl<'de, A: Ord + Deserialize<'de>> serde::de::Visitor<'de> for Visitor<A> {
            type Value = SymbolList<A>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a symbol FQDN or a list of distinct symbol FQDNs")
            }

            fn visit_str<E: serde::de::Error>(self, fqdn: &str) -> Result<SymbolList<A>, E> {
                A::deserialize(serde::de::value::StrDeserializer::<E>::new(fqdn))
                    .map(SymbolList::one)
            }

            fn visit_seq<S: serde::de::SeqAccess<'de>>(
                self,
                mut listed: S,
            ) -> Result<SymbolList<A>, S::Error> {
                let mut fqdns = Vec::new();
                while let Some(Listed(fqdn)) = listed.next_element::<Listed<A>>()? {
                    if fqdns.len() == SYMBOL_FQDNS_MAX {
                        return Err(serde::de::Error::custom(SymbolFqdnsViolation::TooMany));
                    }
                    fqdns.push(fqdn);
                }
                SymbolList::new(fqdns).map_err(serde::de::Error::custom)
            }
        }
        deserializer.deserialize_any(Visitor(std::marker::PhantomData))
    }
}

impl<A: JsonSchema> JsonSchema for SymbolList<A> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        format!("SymbolList_{}", A::schema_name()).into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let fqdn = generator.subschema_for::<A>();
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
            (Some(path), None) => SourceAddress::local_file(path.0.clone()),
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
    /// The read found nothing it can answer for this exact selection.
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

impl SymbolUnavailableReason {
    /// Converts a failed selection into one typed error for the requested operation.
    #[must_use]
    pub fn read_error(self, operation: &str) -> rift_error::RiftError {
        rift_error::errors::server::read_unavailable()
            .operation(operation)
            .detail(self.as_ref())
            .error()
    }
}

#[cfg(test)]
mod tests;
