//! Exact logical symbol reads and their declaration projections.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    documentation::DocumentationContext,
    identity::{Registry, SymbolIdentity},
    read::{
        PAGE_LIMIT_MAX, ProjectPath, ReadWarning, SourceUnitId, Symbol, SymbolHistory, SymbolId,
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

/// The immutable serving view and the expiry promised by its owner.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CapturedView {
    /// Selects the same workspace, owner, applicability and accepted index revision.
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
        "id": "rift://symbol/local/rust/app/parser#parse",
        "include": {
            "documentation": true
        }
    }
]))]
pub struct ExactSymbolParams {
    /// Canonical symbol address.
    #[serde(deserialize_with = "deserialize_symbol_id")]
    #[schemars(with = "crate::identity::SymbolIdentity")]
    pub id: SymbolId,
    /// Selects the defining registry of a package symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<Registry>,
    /// Requested projections. Omitted requests none. A declaration's source is read by
    /// `facets` with `symbol`.
    #[serde(default, skip_serializing_if = "SymbolInclude::is_empty")]
    pub include: SymbolInclude,
    /// The revision to read. A git revision reads that commit of a project, a tree
    /// revision reads the served working tree, and a release revision selects the release
    /// of a package or runtime `id`'s owner. Omitted reads the served working tree, or for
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
        "id": "rift://symbol/cargo/itoa/rust/itoa#Buffer",
        "registry": "crates.io",
        "revision": "rift://revision/cargo/crates.io/itoa@1.0.18"
    },
    {
        "id": [
            "rift://symbol/cargo/itoa/rust/itoa#Buffer",
            "rift://symbol/cargo/itoa/rust/itoa#Integer"
        ],
        "registry": "crates.io",
        "revision": "rift://revision/cargo/crates.io/itoa@1.0.18"
    }
]))]
pub struct ExactSymbolsParams {
    /// Canonical symbol address, or a list of distinct addresses. The answer holds one entry
    /// per address, in request order.
    pub id: SymbolIds,
    /// Selects the defining registry of each package symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<Registry>,
    /// Requested projections. Omitted requests none.
    #[serde(default, skip_serializing_if = "SymbolInclude::is_empty")]
    pub include: SymbolInclude,
    /// The release to read, of the owner of every `id`. Omitted reads each symbol at the newest
    /// collected release of its owner.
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
    /// The read of the one symbol `id` of this request.
    #[must_use]
    pub fn exact(&self, id: &SymbolId) -> ExactSymbolParams {
        ExactSymbolParams {
            id: id.clone(),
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
            id: SymbolIds::one(request.id),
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
    #[schemars(length(min = 1, max = SYMBOL_IDS_MAX))]
    pub symbols: Vec<ExactSymbolResult>,
}

pub(crate) fn deserialize_symbol_id<'de, D>(deserializer: D) -> Result<SymbolId, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    SymbolId::parse(&value).map_err(serde::de::Error::custom)
}

/// Most symbol IDs one request names.
pub const SYMBOL_IDS_MAX: usize = 100;

/// Why a list of symbol IDs is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SymbolIdsViolation {
    /// The list names no symbol ID.
    Empty,
    /// The list names more than [`SYMBOL_IDS_MAX`] symbol IDs.
    TooMany,
    /// The list names one symbol ID twice.
    Repeated,
}

impl std::fmt::Display for SymbolIdsViolation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => formatter.write_str("a symbol list names at least one symbol ID"),
            Self::TooMany => write!(
                formatter,
                "a symbol list names at most {SYMBOL_IDS_MAX} symbol IDs"
            ),
            Self::Repeated => formatter.write_str("a symbol list names each symbol ID once"),
        }
    }
}

impl std::error::Error for SymbolIdsViolation {}

/// One symbol ID or a list of distinct symbol IDs, at most [`SYMBOL_IDS_MAX`]. A single ID
/// and a one-element list name the same request; it serializes as the single ID.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SymbolIds(Vec<SymbolId>);

impl SymbolIds {
    /// Selects one symbol.
    #[must_use]
    pub fn one(id: SymbolId) -> Self {
        Self(vec![id])
    }

    /// Selects every ID of `ids`, in order.
    ///
    /// # Errors
    ///
    /// Returns the [`SymbolIdsViolation`] `ids` breaks.
    pub fn new(ids: Vec<SymbolId>) -> Result<Self, SymbolIdsViolation> {
        if ids.is_empty() {
            return Err(SymbolIdsViolation::Empty);
        }
        if ids.len() > SYMBOL_IDS_MAX {
            return Err(SymbolIdsViolation::TooMany);
        }
        let distinct = ids.iter().collect::<std::collections::BTreeSet<_>>();
        if distinct.len() != ids.len() {
            return Err(SymbolIdsViolation::Repeated);
        }
        Ok(Self(ids))
    }

    /// The selected IDs in request order.
    #[must_use]
    pub fn as_slice(&self) -> &[SymbolId] {
        &self.0
    }

    /// The selected IDs in request order.
    pub fn iter(&self) -> std::slice::Iter<'_, SymbolId> {
        self.0.iter()
    }
}

impl<'a> IntoIterator for &'a SymbolIds {
    type Item = &'a SymbolId;
    type IntoIter = std::slice::Iter<'a, SymbolId>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl Serialize for SymbolIds {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0.as_slice() {
            [one] => one.serialize(serializer),
            many => many.serialize(serializer),
        }
    }
}

/// One canonical symbol ID inside a list.
struct ListedSymbolId(SymbolId);

impl<'de> Deserialize<'de> for ListedSymbolId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = ListedSymbolId;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a symbol ID")
            }

            fn visit_str<E: serde::de::Error>(self, id: &str) -> Result<ListedSymbolId, E> {
                SymbolId::parse(id).map(ListedSymbolId).map_err(E::custom)
            }
        }
        deserializer.deserialize_str(Visitor)
    }
}

impl<'de> Deserialize<'de> for SymbolIds {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = SymbolIds;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a symbol ID or a list of distinct symbol IDs")
            }

            fn visit_str<E: serde::de::Error>(self, id: &str) -> Result<SymbolIds, E> {
                SymbolId::parse(id).map(SymbolIds::one).map_err(E::custom)
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut listed: A,
            ) -> Result<SymbolIds, A::Error> {
                let mut ids = Vec::new();
                while let Some(ListedSymbolId(id)) = listed.next_element()? {
                    if ids.len() == SYMBOL_IDS_MAX {
                        return Err(serde::de::Error::custom(SymbolIdsViolation::TooMany));
                    }
                    ids.push(id);
                }
                SymbolIds::new(ids).map_err(serde::de::Error::custom)
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

impl JsonSchema for SymbolIds {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SymbolIds".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        let id = generator.subschema_for::<SymbolIdentity>();
        schemars::json_schema!({
            "oneOf": [
                id,
                {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": SYMBOL_IDS_MAX,
                    "uniqueItems": true,
                    "items": id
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

/// One source binding for a logical object. Source-less objects have no bindings.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolDeclaration {
    /// Contextual owner and source kind of this declaration's source.
    pub origin: SymbolOrigin,
    /// Repository-relative path. Exactly one of `path` and `unit` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<ProjectPath>,
    /// Released source unit. Exactly one of `path` and `unit` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<SourceUnitId>,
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

impl SymbolDeclaration {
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
    Owner,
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
    /// Exact release of the same defining owner.
    Version,
}

/// An actual object proposed after a valid exact miss.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolAlternative {
    /// The candidate's actual canonical identity, including its exact owner and version.
    #[serde(deserialize_with = "deserialize_symbol_id")]
    #[schemars(with = "crate::identity::SymbolIdentity")]
    pub id: SymbolId,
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
    #[serde(deserialize_with = "deserialize_symbol_id")]
    #[schemars(with = "crate::identity::SymbolIdentity")]
    pub id: SymbolId,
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
    /// Accepted facts do not cover this exact selection.
    InsufficientCoverage,
    /// The requested captured view expired or was explicitly removed.
    ViewExpired,
    /// The captured view belongs to another workspace or scope mapping.
    ViewContext,
}

/// Exactly one logical object, definite absence, or explicit selection unavailability.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
#[schemars(extend("examples" = [
    {
        "outcome": "unavailable",
        "id": "rift://symbol/local/rust/app/parser#parse",
        "reason": "insufficient_coverage"
    }
]))]
pub enum ExactSymbolResult {
    /// The exact identity was established, even when it has no source declarations.
    Found {
        /// One logical symbol. Its established `id` is required by read validation.
        symbol: Box<Symbol>,
        /// The revision this answer was read at: a commit, a release, or a working tree.
        revision: Revision,
        /// Declaration bindings in deterministic source order.
        #[schemars(length(max = PAGE_LIMIT_MAX))]
        declarations: Vec<SymbolDeclaration>,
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
        /// Warnings, including incomplete candidate work.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        warnings: Vec<ReadWarning>,
    },
    /// The exact selection cannot establish presence or absence.
    Unavailable {
        /// The requested exact canonical identity.
        #[serde(deserialize_with = "deserialize_symbol_id")]
        #[schemars(with = "crate::identity::SymbolIdentity")]
        id: SymbolId,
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
    pub fn is_valid_for(&self, requested: &SymbolId) -> bool {
        self.is_valid_for_selection(requested, None)
    }

    /// Checks an exact answer against its requested address and defining registry.
    #[must_use]
    pub fn is_valid_for_request(&self, request: &ExactSymbolParams) -> bool {
        self.is_valid_for_selection(&request.id, request.registry.as_ref())
    }

    fn is_valid_for_selection(&self, requested: &SymbolId, registry: Option<&Registry>) -> bool {
        let Ok(identity) = SymbolIdentity::parse(requested.as_str()) else {
            return false;
        };
        let answered = self
            .revision()
            .is_none_or(|revision| revision.answers_for_symbol(&identity, registry));
        answered
            && match self {
                Self::Found {
                    symbol,
                    declarations,
                    history,
                    ..
                } => {
                    symbol.id.as_ref() == Some(requested)
                        && history
                            .as_ref()
                            .is_none_or(|history| history.is_valid_for(requested))
                        && identity.language() == &symbol.language
                        && u64::try_from(declarations.len())
                            .is_ok_and(|length| length <= PAGE_LIMIT_MAX)
                        && declarations
                            .iter()
                            .all(|declaration| declaration.is_valid_for(symbol))
                }
                Self::Missing {
                    symbol_not_found, ..
                } => {
                    symbol_not_found.id == *requested
                        && SymbolId::parse(requested.as_str()).is_ok()
                        && symbol_not_found.alternatives.len() <= 3
                        && symbol_not_found
                            .alternatives
                            .iter()
                            .all(|candidate| SymbolId::parse(candidate.id.as_str()).is_ok())
                }
                Self::Unavailable { id, .. } => {
                    id == requested && SymbolId::parse(id.as_str()).is_ok()
                }
            }
    }
}

#[cfg(test)]
mod tests;
