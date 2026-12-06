//! Wire models for the Rift MCP read tools.
//!
//! Every type here is a wire contract: serde attributes define exactly what
//! the server accepts and returns, and the MCP server derives its advertised
//! request and response schemas from these definitions.

use crate::configuration::Duration;
use crate::dependencies::RequestedPackage;
use crate::schema;
use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Most characters a public symbol name or declaration lookup name carries.
pub const SYMBOL_NAME_CHARACTERS_MAX: usize = 4096;
/// Most project declarations proposed when a lookup finds no match.
pub const SYMBOL_ALTERNATIVES_MAX: usize = 3;

/// The ASCII punctuation an identity's path keeps literal: the RFC 3986 path set less its
/// alphanumerics, spelled in the order a regular-expression character class takes, with `-`
/// last. `rift_core::encode_path` escapes every other byte, and that crate's own test binds
/// its escape set to this spelling, so a pattern cannot drift from the encoder that mints the
/// values it describes.
macro_rules! identity_path_punctuation {
    () => {
        r"._~!$&'()*+,;=:@/-"
    };
}

/// One character of a `rift://` identity's path: a kept byte, or one percent-escape.
macro_rules! identity_path_character {
    () => {
        concat!(
            r"(?:[A-Za-z0-9",
            identity_path_punctuation!(),
            r"]|%[0-9A-F]{2})"
        )
    };
}

/// A character class of what one project path segment holds - anything but the `/`
/// separator, a backslash, or a control character - less the characters `$excluded` names.
macro_rules! project_path_class {
    ($($excluded:literal)?) => {
        concat!(r"[^\\\u0000-\u001F\u007F/", $($excluded,)? "]")
    };
}

/// One project path segment other than `.` and `..`: a run holding a character other than
/// `.`, or three dots or more.
macro_rules! project_path_segment {
    () => {
        concat!(
            r"(?:\.*",
            project_path_class!("."),
            project_path_class!(),
            r"*|\.{3,})"
        )
    };
}

/// The first segment of a project path: one `project_path_segment!` other than `.rift`,
/// spelled out prefix by prefix, since the regex dialects a JSON Schema pattern must
/// satisfy share no lookahead.
macro_rules! project_path_first_segment {
    () => {
        concat!(
            "(?:",
            project_path_class!("."),
            project_path_class!(),
            r"*|\.\.",
            project_path_class!(),
            r"+|\.",
            project_path_class!(".r"),
            project_path_class!(),
            r"*|\.r(?:",
            project_path_class!("i"),
            project_path_class!(),
            "*|i(?:",
            project_path_class!("f"),
            project_path_class!(),
            "*|f(?:",
            project_path_class!("t"),
            project_path_class!(),
            "*|t",
            project_path_class!(),
            "+)?)?)?)"
        )
    };
}

/// The ASCII punctuation an identity's path keeps literal, for the tests that bind the encoder
/// and the served patterns to one alphabet.
pub const IDENTITY_PATH_PUNCTUATION: &str = identity_path_punctuation!();
/// The character class every served `rift://` identity pattern uses for its path.
pub const IDENTITY_PATH_CHARACTER: &str = identity_path_character!();

/// The spelling [`Language::identity_segment`] and [`Language::from_identity_segment`]
/// agree on: one lowercase language word, or two joined by `:`. The
/// `[languages.<identity>]` configuration table key uses the same grammar.
pub(crate) const LANGUAGE_IDENTITY_PATTERN: &str = r"^[a-z][a-z0-9._-]*(?::[a-z][a-z0-9._-]*)?$";
/// Longest accepted language name or dialect word, in bytes.
pub(crate) const LANGUAGE_WORD_BYTES_MAX: usize = 64;
/// Longest accepted language identity segment: two words joined by one colon.
pub(crate) const LANGUAGE_IDENTITY_BYTES_MAX: usize = LANGUAGE_WORD_BYTES_MAX * 2 + 1;

// Search-specific models (`SearchParams`, `PathSelector`, and their neighbors) live in
// `search` so this module stays below its size bound; re-exporting them here keeps every
// existing `rift_protocol::read::SearchParams`-style path resolving.
pub use crate::search::{
    CHANGE_BASE_FIELD, CHANGE_HEAD_FIELD, COMMIT_MESSAGE_BYTES_MAX, COMMIT_PATHS_MAX, ChangeHead,
    ChangeTree, CommitHit, GraphHop, HopDirection, MatchedField, PathPattern, PathPatternViolation,
    PathSelector, ResultOrder, SEARCH_CHANGE_HEAD_DEFAULT, SEARCH_CHANGE_PATHS_MAX,
    SEARCH_PATTERN_CHARS_MAX, SEARCH_TRAVERSAL_DEPTH_DEFAULT, SEARCH_TRAVERSAL_DEPTH_MAX,
    SEARCH_TRAVERSAL_DEPTH_MIN, SEARCH_TRAVERSAL_KINDS_MAX, SearchChange, SearchHit,
    SearchHitTarget, SearchInclude, SearchParams, SearchParamsTarget, SearchResult,
    SearchTraversal, SymbolChange, TraversalDirection,
};
// Diagnostic-family models (`Diagnostic`, its context, and their neighbors) live in
// `diagnostic` so this module stays below its size bound; re-exporting them here keeps every
// existing `rift_protocol::read::Diagnostic`-style path resolving.
pub use crate::diagnostic::{
    Diagnostic, DiagnosticContext, DiagnosticContextSource, DiagnosticContinuation,
    DiagnosticRelated, DiagnosticReliability, DiagnosticTag,
};

/// The first eight lowercase hex characters of a SHA-256. The full digest is computed and
/// compared internally; only this short form ever reaches the wire.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct Digest(
    #[schemars(example = &"3f9a1c2e")]
    #[schemars(regex(pattern = r"^[0-9a-f]{8}$"))]
    pub String,
);

/// One working tree revision, `<origin>.<serial>`: the origin names the index store in 16
/// lowercase hex characters, and the serial moves on each publication that changes a file.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct TreeRevision(
    #[schemars(example = &"4e1b6c1ab5d6ddbd.1764460800000123")]
    #[schemars(regex(pattern = r"^[0-9a-f]{16}\.(?:0|[1-9][0-9]{0,19})$"))]
    pub String,
);

/// One block of documentation attached to a declaration, in the markup it was written in.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct Documentation {
    /// Markup the comment text uses.
    pub format: DocumentationFormat,
    /// The body of the comment, with the comment syntax stripped.
    pub text: String,
}

/// Which markup the text is written in, since whoever displays a doc comment is the one that
/// renders it.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum DocumentationFormat {
    /// Plain text with no markup to render.
    Plain,
    /// Markdown as authored in the source.
    Markdown,
}

/// A provider-local kind preserving the construct name used by that language implementation.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct ExactKind(#[schemars(regex(pattern = r"^[A-Za-z][A-Za-z0-9._-]*$"))] pub String);

impl ExactKind {
    /// Whether the kind has the form the schema pattern advertises: an ASCII letter, then
    /// ASCII letters, digits, `.`, `_`, or `-`.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        is_kind_word(&self.0)
    }
}

impl TryFrom<String> for ExactKind {
    type Error = ExactKindError;

    fn try_from(kind: String) -> Result<Self, Self::Error> {
        if is_kind_word(&kind) {
            Ok(Self(kind))
        } else {
            Err(ExactKindError { kind })
        }
    }
}

/// A kind outside the form [`ExactKind`] advertises.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExactKindError {
    kind: String,
}

impl ExactKindError {
    /// The kind that was refused.
    #[must_use]
    pub fn kind(&self) -> &str {
        &self.kind
    }
}

impl std::fmt::Display for ExactKindError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "kind {:?} must start with an ASCII letter followed by ASCII letters, digits, `.`, \
             `_`, or `-`, such as `function` or `type_alias`",
            self.kind
        )
    }
}

impl std::error::Error for ExactKindError {}

/// Whether one kind matches the form `ExactKind` advertises.
fn is_kind_word(kind: &str) -> bool {
    let mut bytes = kind.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// A reverse-domain namespaced extension or extension-operation identifier.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct ExtensionKey(
    #[schemars(regex(pattern = r"^[a-z0-9]+(?:[.-][a-z0-9]+)+\.[A-Za-z][A-Za-z0-9_-]*$"))]
    pub  String,
);

/// Extension value shaped by the schema advertised for its key.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionValue {
    /// The value itself, shaped by whatever that key advertises. Rift carries it
    /// and never interprets it.
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub data: serde_json::Value,
}

/// Facts a provider carries that the model has no field for, under a reverse-domain key.
/// Keys and values use RFC 8785 canonical JSON. Consumers skip entries they do not
/// implement.
#[derive(Clone, Debug, Default, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct Extensions(pub BTreeMap<ExtensionKey, ExtensionValue>);

impl Extensions {
    /// Whether this holds no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One declaration a name lookup found.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = schema::symbol_lookup_hit_addresses_one_location)]
pub struct SymbolLookupHit {
    /// The declaration that matched.
    pub symbol: Symbol,
    /// Project-relative path, present for a declaration that belongs to the project.
    /// Exactly one of `path` and `unit` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<ProjectPath>,
    /// Source-catalog unit, present for a declaration that belongs to a dependency or the
    /// standard library. Exactly one of `path` and `unit` is present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<SourceUnitId>,
    /// Byte range of the declaration within `path` or `unit`.
    pub range: TextRange,
    /// The 1-based source line where the declaration begins.
    #[schemars(range(min = 1_u64))]
    pub line: u64,
    /// The symbol's timeline, present when `include.history` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<SymbolHistory>,
    /// Exact documentation references, present only when `include.documentation` is `true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<crate::documentation::DocumentationContext>,
}

/// The optional `symbols` projections the caller opts into. An omitted member is `false`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(example = serde_json::json!({"documentation": true}))]
pub struct SymbolInclude {
    /// Attaches bounded documentation referring to the exact declaration.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub documentation: bool,
    /// Attaches the symbol's timeline: the commits that touched a project symbol, or the
    /// collected releases that introduced, changed, or removed a package or runtime symbol.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub history: bool,
}

impl SymbolInclude {
    /// Whether the caller opted into no projection.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.documentation && !self.history
    }
}

/// Gets declarations by name, with each declaration's location and the projections
/// `include` selects.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.4"))]
#[schemars(extend("examples" = [
    {
        "name": "ReadService",
        "language": "rust",
        "include": {
            "history": true
        },
        "max_results": 5,
        "page": 1
    },
    {
        "name": "Deserialize",
        "max_results": 10,
        "page": 1
    },
    {
        "name": "spawn",
        "scope": "all",
        "max_results": 5
    },
    {
        "name": "spawn",
        "scope": "global",
        "packages": [
            {
                "manager": "cargo",
                "name": "tokio",
                "version": "1.47.1"
            }
        ],
        "max_results": 5
    }
]))]
pub struct SymbolLookupParams {
    /// The declaration name to look up - a name, not a full `SymbolFqdn` or free-text
    /// query; `search` takes free text. The server ranks exact original name or qualified-name
    /// spelling first, followed by case-insensitive exact, prefix, and qualified-name substring
    /// matches. Every tier joins the result set, so a substring match still answers after
    /// the exact and prefix matches.
    #[schemars(length(min = 1, max = 4096))]
    pub name: String,
    /// Narrows the answer to one language. Omitted searches every served language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<Language>,
    /// Which declarations the lookup searches: the project tree, the dependency
    /// packages, or both. Omitted, `local`. The server refuses a scope beyond `local`
    /// together with a git `revision`, since package facts are served for the current tree
    /// alone.
    #[serde(default)]
    pub scope: SearchScope,
    /// Packages this lookup reads beside the ones the workspace's manifests and
    /// lockfiles name, at most 64. An entry naming a package the workspace depends on
    /// replaces that package's versions for this read, and an entry naming another
    /// package adds it. The server refuses `packages` beside the `local` scope, since a
    /// project read consults no package, and beside a git `revision`, since package facts
    /// are served for the current tree alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 64))]
    pub packages: Vec<RequestedPackage>,
    /// Optional hit fields to attach. Omitted attaches neither `history` nor
    /// `documentation`. A declaration's source is read by `facets` with `fqdn`.
    #[serde(default, skip_serializing_if = "SymbolInclude::is_empty")]
    pub include: SymbolInclude,
    /// Most hits to return in one page, at most 10,000; the server refuses a larger
    /// `max_results` naming the field. The server's result bound caps the set itself, and an
    /// answer whose set reached it warns `results_truncated`.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = PAGE_LIMIT_MAX))]
    pub max_results: u64,
    /// 1-based page of the result set to serve, sized by `max_results`. A `page` past
    /// the last page returns an empty page whose `pagination` carries the requested
    /// `page` and the true `pages`.
    #[serde(default = "default_symbol_lookup_params_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// The revision to read: a git revision reads that commit, a tree revision the served
    /// working tree. Omitted reads the served working tree. The server refuses a git
    /// revision when the workspace has no version-control repository, and a tree revision
    /// once the index serves another tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<crate::revision::Revision>,
}

fn default_symbol_lookup_params_page() -> u64 {
    PAGE_DEFAULT
}

/// One page of declarations matching a name.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = schema::declare_symbol_lookup_result_empty_defaults)]
#[schemars(extend("examples" = [
    {
        "hits": [
            {
                "symbol": {
                    "fqdn": "rift://symbol/local/~/rust/app/config#load_config",
                    "language": "rust",
                    "name": "load_config",
                    "kind": "function",
                    "kinds": [
                        "value",
                        "callable",
                        "public"
                    ],
                    "visibility": "pub",
                    "types": [
                        {
                            "role": "return",
                            "origin": "declared",
                            "type": {
                                "language": "rust",
                                "source": "Result<Config, ConfigError>"
                            }
                        }
                    ],
                    "signatures": [
                        {
                            "display": "pub fn load_config(path: &Path) -> Result<Config, ConfigError>",
                            "links": [
                                {
                                    "range": {
                                        "start": 42,
                                        "end": 48
                                    },
                                    "symbol": "rift://symbol/local/~/rust/app/config#Config"
                                }
                            ],
                            "language": "rust",
                            "parameters": [
                                {
                                    "name": "path",
                                    "types": [
                                        {
                                            "role": "parameter",
                                            "origin": "declared",
                                            "type": {
                                                "language": "rust",
                                                "source": "&Path"
                                            }
                                        }
                                    ],
                                    "optional": false,
                                    "variadic": false
                                }
                            ],
                            "returns": [
                                {
                                    "role": "return",
                                    "origin": "declared",
                                    "type": {
                                        "language": "rust",
                                        "source": "Result<Config, ConfigError>"
                                    }
                                }
                            ]
                        }
                    ],
                    "documentation": [
                        {
                            "format": "markdown",
                            "text": "Loads the workspace configuration from `rift.toml`."
                        }
                    ]
                },
                "path": "src/config.rs",
                "line": 10,
                "range": {
                    "start": 162,
                    "end": 355
                },
                "history": {
                    "symbol": "rift://symbol/local/~/rust/app/config#load_config",
                    "edges": [
                        {
                            "edge": "changed_in",
                            "commit": {
                                "revision": "rift://revision/git/1f2080e49da12fee4431e6872630509355cd62d1",
                                "path": "src/config.rs",
                                "timestamp": "2026-08-21T14:03:22+00:00",
                                "summary": "Return ConfigError from load_config",
                                "author": {
                                    "name": "Alice",
                                    "email": "alice@example.com"
                                }
                            },
                            "change": "signature_changed"
                        },
                        {
                            "edge": "introduced_in",
                            "commit": {
                                "revision": "rift://revision/git/8259026556ceae156a29adb53178c842ca32c4a2",
                                "path": "src/config.rs",
                                "timestamp": "2026-08-17T09:41:05+00:00",
                                "summary": "Add workspace configuration loading",
                                "author": {
                                    "name": "Alice",
                                    "email": "alice@example.com"
                                }
                            }
                        },
                        {
                            "edge": "co_changes",
                            "symbol": "rift://symbol/local/~/rust/app/config#Config",
                            "commits": 2
                        }
                    ],
                    "complete": true
                }
            }
        ],
        "pagination": {
            "page": 1,
            "pages": 1,
            "max_results": 10,
            "total": 1
        }
    }
]))]
pub struct SymbolLookupResult {
    /// The declarations on this page, best match first.
    pub hits: Vec<SymbolLookupHit>,
    /// Where this page sits in the full result set under the request's `max_results`.
    pub pagination: Pagination,
    /// Warnings attached to this result. Absent when there is nothing to warn about.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<ReadWarning>,
}

/// A language name and its optional dialect. The pair is the identity facts are filed under,
/// so `sql` and `sql:postgresql` are two languages with two symbol spaces. Serializes as one
/// string: `name`, or `name:dialect` when a dialect is set.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct Language {
    /// The language name, such as `sql`, `json`, or `css`. Lowercase, so `TypeScript` and
    /// `typescript` cannot split one language into two identity spaces.
    pub name: String,
    /// A dialect whose syntax or semantics differ within the language, such as
    /// `postgresql`, `jsonc`, or `scss`. Lowercase, as `name` is.
    pub dialect: Option<String>,
}

impl Language {
    /// The segment a `SymbolFqdn` files this identity under.
    ///
    /// `name` alone, or `name:dialect` when a dialect is set - the two
    /// spellings the `SymbolFqdn` pattern advertises after its `rift://symbol/` prefix.
    #[must_use]
    pub fn identity_segment(&self) -> String {
        match &self.dialect {
            Some(dialect) => format!("{}:{dialect}", self.name),
            None => self.name.clone(),
        }
    }

    /// Parses the exact segment form [`Self::identity_segment`] returns.
    ///
    /// # Errors
    ///
    /// Returns [`LanguageIdentityError`] when the segment is not one lowercase
    /// language word or two such words separated by one colon.
    pub fn from_identity_segment(segment: &str) -> Result<Self, LanguageIdentityError> {
        let (name, dialect) = match segment.split_once(':') {
            Some((name, dialect)) if !dialect.contains(':') => (name, Some(dialect)),
            Some(_) => return Err(LanguageIdentityError::new(segment)),
            None => (segment, None),
        };
        if !is_language_word(name) || dialect.is_some_and(|dialect| !is_language_word(dialect)) {
            return Err(LanguageIdentityError::new(segment));
        }
        Ok(Self {
            name: name.to_owned(),
            dialect: dialect.map(str::to_owned),
        })
    }
}

impl TryFrom<String> for Language {
    type Error = LanguageIdentityError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::from_identity_segment(&text)
    }
}

impl From<Language> for String {
    fn from(language: Language) -> Self {
        language.identity_segment()
    }
}

impl JsonSchema for Language {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Language".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> Schema {
        schemars::json_schema!({
            "type": "string",
            "pattern": LANGUAGE_IDENTITY_PATTERN,
            "maxLength": LANGUAGE_IDENTITY_BYTES_MAX,
            "examples": ["rust"],
            "description": "A language name and its optional dialect, joined by `:`. \
                            `sql` and `sql:postgresql` are two languages with two symbol \
                            spaces."
        })
    }
}

/// A language identity segment outside the `name` or `name:dialect` form.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LanguageIdentityError {
    segment: String,
}

impl LanguageIdentityError {
    fn new(segment: &str) -> Self {
        Self {
            segment: segment.to_owned(),
        }
    }

    /// The segment that failed to parse.
    #[must_use]
    pub fn segment(&self) -> &str {
        &self.segment
    }
}

impl std::fmt::Display for LanguageIdentityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "language identity {:?} must use `name` or `name:dialect` with lowercase words",
            self.segment
        )
    }
}

impl std::error::Error for LanguageIdentityError {}

/// Whether one word matches the language identity form.
fn is_language_word(word: &str) -> bool {
    let mut characters = word.chars();
    let starts_lowercase = characters
        .next()
        .is_some_and(|first| first.is_ascii_lowercase());
    starts_lowercase
        && word.len() <= LANGUAGE_WORD_BYTES_MAX
        && characters.all(|character| {
            character.is_ascii_lowercase()
                || character.is_ascii_digit()
                || matches!(character, '.' | '_' | '-')
        })
}

/// One syntax element with its source text. Inside a symbol's facet, `index` counts from 0 in
/// the facet's item subtree. Outside every facet, `index` counts from 0 in the source unit.
/// Both counts follow pre-order and skip the subtrees of nested facets. The address selects a
/// syntax element at the answer's `revision`.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = schema::declare_syntax_element_empty_defaults)]
pub struct SyntaxElement {
    /// Unit and byte range of the enclosing facet. Absent for syntax outside every facet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facet: Option<SourceUnitSpan>,
    /// Pre-order position inside the facet, or inside the unit when `facet` is absent.
    /// The facet's item syntax element and the unit's file syntax element are 0.
    #[schemars(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]
    pub index: u64,
    /// The source unit the syntax element is written in: a project file, as
    /// `rift://source/project/src/lib.rs`, or a package or runtime source unit for a syntax element of
    /// a package or runtime symbol. It names no revision; the answer's `revision` does.
    pub unit: SourceUnitId,
    /// The grammar that produced this syntax element. It belongs to the identity because two
    /// providers can produce different trees over the same file bytes.
    pub language: Language,
    /// What the syntax element is in the provider's vocabulary, such as `fn_item`, `mapping.key`, or
    /// `selector.class`.
    pub kind: ExactKind,
    /// Portable structural classification, so a query can ask for bodies or imports without
    /// knowing the grammar that produced them. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<SyntaxKind>,
    /// The bytes it spans, as offsets into the file.
    pub range: TextRange,
    /// The syntax element's exact source text: the bytes `range` spans at the read's revision.
    pub source: String,
    /// The syntax element's named parts, including its function body and documentation. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub regions: Vec<FacetRegion>,
    /// `index` of the syntax element this one is nested inside, in the same facet or unit. Absent
    /// for syntax element 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]
    pub parent: Option<u64>,
    /// Syntax facts the model has no field for, namespaced by the provider that emitted
    /// them. Absent when empty.
    #[serde(default, skip_serializing_if = "Extensions::is_empty")]
    pub extensions: Extensions,
}

/// Portable structural kinds, so a filter can ask for bodies or imports without knowing the
/// grammar that produced them.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SyntaxKind {
    /// Introduces a name.
    Declaration,
    /// Supplies the implementation behind a declared name.
    Definition,
    /// The implementation part of a declaration.
    Body,
    /// A delimited group of statements.
    Block,
    /// One executable step.
    Statement,
    /// Computes a value.
    Expression,
    /// Spells a type.
    TypeExpression,
    /// Brings an external name into scope.
    Import,
    /// Exposes a name outside its unit.
    Export,
    /// A declared input of a callable.
    Parameter,
    /// A value passed at a call site.
    Argument,
    /// A decorator or attribute qualifying a construct.
    Annotation,
    /// Commentary the language ignores.
    Comment,
    /// A name as written in the source.
    Identifier,
    /// A value written out directly.
    Literal,
    /// A destructuring or match pattern.
    Pattern,
    /// Produced by a tool rather than authored.
    Generated,
    /// Belongs to test code.
    Test,
}

/// The kind of the syntax element that spans one whole source unit. Every source unit has one, the
/// outermost syntax element of its tree, whether or not a syntax provider parses the unit.
pub const FILE_SYNTAX_ELEMENT_KIND: &str = "file";

/// The language of a source unit no syntax provider parses. Its only syntax element is its file syntax element.
pub const TEXT_LANGUAGE_NAME: &str = "text";

impl Language {
    /// The language of a source unit no syntax provider parses: [`TEXT_LANGUAGE_NAME`], with
    /// no dialect.
    #[must_use]
    pub fn text() -> Self {
        Self {
            name: TEXT_LANGUAGE_NAME.to_owned(),
            dialect: None,
        }
    }
}

/// One named part of a syntax element, and the bytes it spans.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FacetRegion {
    /// Which part of the syntax element this is.
    pub role: RegionRole,
    /// Offsets into the file, on the same scale as `SyntaxElement.range`.
    pub range: TextRange,
}

/// Reads every declaration of one symbol with its location, source, and syntax structure.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.4"))]
#[schemars(extend("examples" = [
    {
        "fqdn": "rift://symbol/local/~/rust/app/config#load_config"
    },
    {
        "fqdn": [
            "rift://symbol/local/~/rust/app/config#load_config",
            "rift://symbol/local/~/rust/app/config#parse_config"
        ]
    }
]))]
pub struct FacetsToolParams {
    /// The symbol whose declarations the server reads, or a list of distinct symbols. The
    /// answer holds one entry per symbol, in request order. A package or runtime symbol is
    /// read through the global API.
    pub fqdn: crate::symbol_read::SymbolFqdns,
    /// Defining registry of a package symbol. A release revision can also select it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<crate::identity::KnownRegistry>,
    /// Results per page, at most 100.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = FACETS_MAX_RESULTS))]
    pub max_results: u64,
    /// The 1-based page to read.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// The revision to read. Omitted reads the served working tree, or the selected package
    /// or runtime release. The server refuses a tree revision once the index serves another tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<crate::revision::Revision>,
}

impl From<FacetsToolParams> for FacetsParams {
    fn from(params: FacetsToolParams) -> Self {
        Self {
            fqdn: params.fqdn,
            registry: params.registry.map(crate::identity::Registry::from),
            max_results: params.max_results,
            page: params.page,
            revision: params.revision,
        }
    }
}

// The global API request of a facets read: `registry` also names a configured registry
// endpoint, which the MCP `facets` tool (`FacetsToolParams`) does not accept.
/// Reads every declaration of one symbol with its location, source, and syntax structure.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(extend("rift:since" = "v0.0.4"))]
#[schemars(extend("examples" = [
    {
        "fqdn": "rift://symbol/local/~/rust/app/config#load_config"
    },
    {
        "fqdn": [
            "rift://symbol/local/~/rust/app/config#load_config",
            "rift://symbol/local/~/rust/app/config#parse_config"
        ]
    }
]))]
pub struct FacetsParams {
    /// The symbol whose declarations the server reads, or a list of distinct symbols. The
    /// answer holds one entry per symbol, in request order. A package or runtime symbol is
    /// read through the global API.
    pub fqdn: crate::symbol_read::SymbolFqdns,
    /// Defining registry of a package symbol. A release revision can also select it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<crate::identity::Registry>,
    /// Results per page, at most 100.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = FACETS_MAX_RESULTS))]
    pub max_results: u64,
    /// The 1-based page to read.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// The revision to read. Omitted reads the served working tree, or the selected package
    /// or runtime release. The server refuses a tree revision once the index serves another tree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<crate::revision::Revision>,
}

impl FacetsParams {
    /// Reads every declaration of `fqdn`.
    #[must_use]
    pub fn of(fqdn: SymbolFqdn) -> Self {
        Self {
            fqdn: crate::symbol_read::SymbolFqdns::one(fqdn),
            registry: None,
            page: PAGE_DEFAULT,
            max_results: MAX_RESULTS_DEFAULT,
            revision: None,
        }
    }
}

/// Most source bytes in one facets page.
pub const FACETS_SOURCE_BYTES_MAX: u64 = 1_048_576;

/// Most declarations returned by one facets read.
pub const FACETS_DECLARATIONS_MAX: usize = 100;
/// Most declarations returned in one facets page.
pub const FACETS_MAX_RESULTS: u64 = FACETS_DECLARATIONS_MAX as u64;
fn default_max_results() -> u64 {
    MAX_RESULTS_DEFAULT
}
fn default_page() -> u64 {
    PAGE_DEFAULT
}

/// Facets of one symbol, each with its location, source, and syntax structure.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = schema::declare_facets_result_empty_defaults)]
#[schemars(extend("examples" = [
    {
        "fqdn": "rift://symbol/local/~/rust/app/config#Config",
        "declarations": [
            {
                "span": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                "kind": "struct_item",
                "source": {
                    "span": {
                        "unit": "rift://source/project/src/config.rs",
                        "range": {
                            "end": 160,
                            "start": 105
                        }
                    },
                    "text": "pub struct Config {\n    pub root: std::path::PathBuf,\n}"
                },
                "syntax": [
                    {
                        "facet": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                        "kinds": [
                            "declaration",
                            "definition"
                        ],
                        "index": 0,
                        "kind": "struct_item",
                        "language": "rust",
                        "range": {
                            "end": 160,
                            "start": 105
                        },
                        "source": "pub struct Config {\n    pub root: std::path::PathBuf,\n}",
                        "unit": "rift://source/project/src/config.rs"
                    },
                    {
                        "facet": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                        "index": 1,
                        "kind": "visibility_modifier",
                        "language": "rust",
                        "parent": 0,
                        "range": {
                            "end": 108,
                            "start": 105
                        },
                        "source": "pub",
                        "unit": "rift://source/project/src/config.rs"
                    },
                    {
                        "facet": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                        "index": 2,
                        "kind": "type_identifier",
                        "language": "rust",
                        "parent": 0,
                        "range": {
                            "end": 122,
                            "start": 116
                        },
                        "source": "Config",
                        "unit": "rift://source/project/src/config.rs"
                    },
                    {
                        "facet": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                        "index": 3,
                        "kind": "field_declaration_list",
                        "language": "rust",
                        "parent": 0,
                        "range": {
                            "end": 160,
                            "start": 123
                        },
                        "source": "{\n    pub root: std::path::PathBuf,\n}",
                        "unit": "rift://source/project/src/config.rs"
                    },
                    {
                        "facet": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                        "kinds": [
                            "declaration",
                            "definition"
                        ],
                        "index": 4,
                        "kind": "field_declaration",
                        "language": "rust",
                        "parent": 3,
                        "range": {
                            "end": 157,
                            "start": 129
                        },
                        "source": "pub root: std::path::PathBuf",
                        "unit": "rift://source/project/src/config.rs"
                    },
                    {
                        "facet": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                        "index": 5,
                        "kind": "visibility_modifier",
                        "language": "rust",
                        "parent": 4,
                        "range": {
                            "end": 132,
                            "start": 129
                        },
                        "source": "pub",
                        "unit": "rift://source/project/src/config.rs"
                    },
                    {
                        "facet": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                        "index": 6,
                        "kind": "field_identifier",
                        "language": "rust",
                        "parent": 4,
                        "range": {
                            "end": 137,
                            "start": 133
                        },
                        "source": "root",
                        "unit": "rift://source/project/src/config.rs"
                    },
                    {
                        "facet": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                        "index": 7,
                        "kind": "scoped_type_identifier",
                        "language": "rust",
                        "parent": 4,
                        "range": {
                            "end": 157,
                            "start": 139
                        },
                        "source": "std::path::PathBuf",
                        "unit": "rift://source/project/src/config.rs"
                    },
                    {
                        "facet": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                        "index": 8,
                        "kind": "scoped_identifier",
                        "language": "rust",
                        "parent": 7,
                        "range": {
                            "end": 148,
                            "start": 139
                        },
                        "source": "std::path",
                        "unit": "rift://source/project/src/config.rs"
                    },
                    {
                        "facet": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                        "index": 9,
                        "kind": "identifier",
                        "language": "rust",
                        "parent": 8,
                        "range": {
                            "end": 142,
                            "start": 139
                        },
                        "source": "std",
                        "unit": "rift://source/project/src/config.rs"
                    },
                    {
                        "facet": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                        "index": 10,
                        "kind": "identifier",
                        "language": "rust",
                        "parent": 8,
                        "range": {
                            "end": 148,
                            "start": 144
                        },
                        "source": "path",
                        "unit": "rift://source/project/src/config.rs"
                    },
                    {
                        "facet": {"unit": "rift://source/project/src/config.rs", "range": {"start": 105, "end": 160}},
                        "index": 11,
                        "kind": "type_identifier",
                        "language": "rust",
                        "parent": 7,
                        "range": {
                            "end": 157,
                            "start": 150
                        },
                        "source": "PathBuf",
                        "unit": "rift://source/project/src/config.rs"
                    }
                ]
            }
        ],
        "revision": "rift://revision/tree/4e1b6c1ab5d6ddbd.1764460800000123",
        "pagination": {
            "page": 1,
            "pages": 1,
            "max_results": 10,
            "total": 1
        }
    }
]))]
pub struct SymbolFacets {
    /// The symbol whose facets this answer carries.
    pub fqdn: SymbolFqdn,
    /// Facets in unit and byte range order. Each facet lists its syntax elements in preorder.
    pub declarations: Vec<crate::facets_read::FacetDeclaration>,
    /// The requested page and complete facet count.
    pub pagination: Pagination,
    /// The revision this answer was read at.
    pub revision: crate::revision::Revision,
    /// The origin selected for a package release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<crate::identity::ReleaseOrigin>,
    /// Conditions affecting this answer. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<ReadWarning>,
}

/// A symbol whose declarations could not be read; the other entries of the answer stand.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UnavailableFacets {
    /// The requested symbol FQDN.
    pub fqdn: SymbolFqdn,
    /// The cause of unavailability.
    pub reason: crate::symbol_read::SymbolUnavailableReason,
}

/// The declarations of one requested symbol, or the cause of unavailability.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum FacetsEntry {
    /// The declarations were read.
    Read(SymbolFacets),
    /// The read of this symbol failed.
    Unavailable(UnavailableFacets),
}

impl FacetsEntry {
    /// The requested symbol FQDN.
    #[must_use]
    pub const fn fqdn(&self) -> &SymbolFqdn {
        match self {
            Self::Read(facets) => &facets.fqdn,
            Self::Unavailable(unavailable) => &unavailable.fqdn,
        }
    }
}

/// The declarations or cause of unavailability of each symbol, in request order.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = schema::wrap_symbol_facets_examples)]
pub struct FacetsResult {
    /// One entry per requested symbol, in request order.
    #[schemars(length(min = 1, max = crate::symbol_read::SYMBOL_FQDNS_MAX))]
    pub symbols: Vec<FacetsEntry>,
}

/// One package as its package manager identifies it.
#[derive(Clone, Debug, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageIdentity {
    /// Package manager or ecosystem name.
    #[schemars(length(max = 128))]
    pub manager: String,
    /// Canonical registry endpoint, including its path when that path identifies the registry.
    /// Credentials, query and fragment are never part of the registry endpoint.
    #[schemars(length(min = 1, max = 4096))]
    pub registry: String,
    /// Package name in that ecosystem.
    #[schemars(length(max = 4096))]
    pub name: String,
    /// Resolved package version.
    #[schemars(length(max = 4096))]
    pub version: String,
}

/// One exact runtime or compiler release.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeIdentity {
    /// Canonical runtime or compiler name.
    #[schemars(length(min = 1, max = 128))]
    pub runtime: String,
    /// Exact runtime or compiler version.
    #[schemars(length(min = 1, max = 4096))]
    pub version: String,
}

impl PackageIdentity {
    /// Validated package namespace of this package; [`Self::release`] names its
    /// version.
    ///
    /// # Errors
    /// Returns the violated namespace or length bound, or a namespace violation when `version` is
    /// not a canonical release of this package.
    pub fn namespace(&self) -> Result<crate::identity::SymbolNamespace, rift_error::RiftError> {
        if self.manager.len() > 128
            || self.registry.len() > 4096
            || self.name.len() > 4096
            || self.version.len() > 4096
        {
            return Err(crate::identity::SymbolFqdnViolation::Length.into());
        }
        let owner = crate::identity::SymbolNamespace::Package {
            manager: self.manager.clone(),
            registry: self.registry.clone(),
            name: self.name.clone(),
        };
        owner.validate()?;
        if !owner.accepts_release(&self.version) {
            return Err(crate::identity::SymbolFqdnViolation::Namespace.into());
        }
        Ok(owner)
    }

    /// The release revision of this exact package version.
    ///
    /// # Errors
    /// Returns the refusal [`Self::namespace`] names for invalid coordinates.
    pub fn release(&self) -> Result<crate::revision::Revision, rift_error::RiftError> {
        crate::revision::Revision::release(&self.namespace()?, &self.version)
    }
}

impl<'de> Deserialize<'de> for PackageIdentity {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            manager: String,
            registry: String,
            name: String,
            version: String,
        }
        let fields = Fields::deserialize(deserializer)?;
        let package = Self {
            manager: fields.manager,
            registry: fields.registry,
            name: fields.name,
            version: fields.version,
        };
        package
            .namespace()
            .map_err(|_| serde::de::Error::custom("package namespace is invalid"))?;
        Ok(package)
    }
}

impl RuntimeIdentity {
    /// Validated defining runtime or compiler namespace; [`Self::release`] names its version.
    ///
    /// # Errors
    /// Returns the violated namespace or length bound, or a namespace violation when `version` is
    /// not a canonical release of this runtime.
    pub fn namespace(&self) -> Result<crate::identity::SymbolNamespace, rift_error::RiftError> {
        if self.runtime.len() > 128 || self.version.len() > 4096 {
            return Err(crate::identity::SymbolFqdnViolation::Length.into());
        }
        let owner = crate::identity::SymbolNamespace::Runtime {
            runtime: self.runtime.clone(),
        };
        owner.validate()?;
        if !owner.accepts_release(&self.version) {
            return Err(crate::identity::SymbolFqdnViolation::Namespace.into());
        }
        Ok(owner)
    }

    /// The release revision of this exact runtime version.
    ///
    /// # Errors
    /// Returns the refusal [`Self::namespace`] names for invalid coordinates.
    pub fn release(&self) -> Result<crate::revision::Revision, rift_error::RiftError> {
        crate::revision::Revision::release(&self.namespace()?, &self.version)
    }
}

/// Default page for a paginated request.
pub const PAGE_DEFAULT: u64 = 1;
/// Default number of results in one page.
pub const MAX_RESULTS_DEFAULT: u64 = 10;
/// Most results in one declaration lookup page.
pub const PAGE_LIMIT_MAX: u64 = 10_000;

/// The requested page and the size of its complete result set.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Pagination {
    /// The 1-based page this answer serves.
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Page count, zero when the result set is empty.
    pub pages: u64,
    /// Results per page.
    #[schemars(range(min = 1_u64))]
    pub max_results: u64,
    /// Total results within the server's result bound.
    pub total: u64,
}

impl Pagination {
    /// Computes the page count from the complete result count.
    ///
    /// # Panics
    /// Panics when `max_results` is zero.
    #[must_use]
    pub fn new(page: u64, max_results: u64, total: u64) -> Self {
        assert!(max_results > 0, "accepted max_results must be positive");
        Self {
            page,
            pages: total.div_ceil(max_results),
            max_results,
            total,
        }
    }

    /// The first result of this page, or the largest offset on overflow.
    #[must_use]
    pub fn offset(&self) -> usize {
        self.page
            .checked_sub(1)
            .and_then(|page| page.checked_mul(self.max_results))
            .and_then(|offset| usize::try_from(offset).ok())
            .unwrap_or(usize::MAX)
    }
}

/// One parameter of a `Signature`: what it is called, the types bound to it, and how a call
/// may pass it. A receiver is one of these too, held in its own field because it has no
/// position in the parameter list.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[schemars(transform = schema::declare_parameter_empty_defaults)]
pub struct Parameter {
    /// What the parameter is called. Absent where the language allows an unnamed one, as
    /// a positional parameter in a function type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// What it accepts, absent when empty. An array because a declared type and an
    /// inferred one are separate bindings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<TypeBinding>,
    /// Whether a call may leave it out.
    pub optional: bool,
    /// Whether it absorbs the arguments that follow - `*args`, `...rest`.
    pub variadic: bool,
    /// The default value as written in the source. Absent where there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Parameter facts the model has no field for, namespaced by the provider that emitted
    /// them. Absent when empty.
    #[serde(default, skip_serializing_if = "Extensions::is_empty")]
    pub extensions: Extensions,
}

/// One path below the workspace root, using forward slashes and UTF-8 in Unicode NFC - Rift
/// normalizes what it emits and what it accepts, and compares byte-for-byte. The empty path
/// names the root itself. Absolute paths, backslashes, control characters, empty segments,
/// and `.` or `..` segments are refused before the filesystem is touched. The limit is 1000
/// UTF-8 bytes, not characters. A workspace holding two entries whose NFC forms are equal
/// fails the read that touches them with `content_unavailable`.
#[derive(
    Clone, Debug, Default, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct ProjectPath(
    #[schemars(example = &"src/lib.rs")]
    #[schemars(length(max = 1000))]
    #[schemars(regex(
        pattern = concat!(
            "^(?:",
            project_path_first_segment!(),
            "(?:/",
            project_path_segment!(),
            ")*)?$"
        )
    ))]
    pub String,
);

/// Most package and dependency-context warnings one answer carries together: degraded
/// resolvers, then entries no public registry serves, then packages absent from the global
/// publication, then entries a release other than the requested one answers.
pub const DEPENDENCY_WARNINGS_MAX: usize = 8;

/// Most characters the `detail` of one global API warning carries: the longest
/// `requirement_unsatisfied` detail the global API's package fields admit,
/// `<manager>/<name> <requirement> answered by <version>`, at 128 characters of manager and
/// 4,096 characters each of name, requirement, and version.
pub const GLOBAL_WARNING_DETAIL_CHARS_MAX: usize = 12_431;

/// Most `source_unavailable` warnings one answer carries for the files the index left out,
/// in project-path order; when more files are left out, one more warning follows them and
/// counts the rest.
pub const SOURCE_WARNINGS_MAX: usize = 8;

/// Frameworks whose syntax depends on package or component context.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SyntaxFramework {
    /// Angular templates owned by an imported `Component` decorator.
    Angular,
    /// Tailwind directives and classes under a known major version.
    Tailwind,
}

/// The public field bound that omitted one retained object from a read answer.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(try_from = "ObjectUnavailableInput", deny_unknown_fields)]
#[schemars(!try_from)]
pub struct ObjectUnavailable {
    /// Physical source unit, paired with `range`, or absent for a source-less object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<SourceUnitId>,
    /// Original declaration range, paired with `unit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range: Option<TextRange>,
    /// Full original qualified name of the retained object.
    pub qualified_name: String,
    /// Public field whose bound the object crossed.
    #[schemars(length(min = 1, max = 128))]
    pub field: String,
    /// Enforced public field bound.
    #[schemars(range(min = 1_u64))]
    pub bound: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ObjectUnavailableInput {
    #[serde(default, deserialize_with = "crate::index::warning::present")]
    unit: (bool, Option<SourceUnitId>),
    #[serde(default, deserialize_with = "crate::index::warning::present")]
    range: (bool, Option<TextRange>),
    qualified_name: String,
    field: String,
    bound: u64,
}

impl TryFrom<ObjectUnavailableInput> for ObjectUnavailable {
    type Error = &'static str;

    fn try_from(input: ObjectUnavailableInput) -> Result<Self, Self::Error> {
        if input.unit.0 != input.range.0
            || !crate::index::warning::object_is_valid(
                input.unit.1.as_ref(),
                input.range.1.as_ref(),
                &input.field,
                input.bound,
            )
        {
            return Err(
                "object_unavailable requires paired source unit and range and valid field bounds",
            );
        }
        Ok(Self {
            unit: input.unit.1,
            range: input.range.1,
            qualified_name: input.qualified_name,
            field: input.field,
            bound: input.bound,
        })
    }
}

/// One warning attached to a read result. The answer stands; the warning carries evidence
/// of a condition the caller weighs before relying on it.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "code", deny_unknown_fields, rename_all = "snake_case")]
#[schemars(transform = schema::pair_identity_unresolved_source)]
pub enum ReadWarning {
    /// One object crossed a public field bound. Its original facts remain retained;
    /// every other admitted object can answer.
    ObjectUnavailable(ObjectUnavailable),
    /// Framework context could not be resolved for one source. Ordinary syntax stands;
    /// framework-specific facts whose context is missing are left out.
    FrameworkContextUnresolved {
        /// The source whose framework context is unresolved.
        unit: SourceUnitId,
        /// The framework whose context could not be established.
        framework: SyntaxFramework,
        /// The missing package version, configuration, or template source.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// The lookup found no declaration under its name, language, and scope.
    /// `alternatives` names up to three project declarations, ordered by the smallest
    /// case-insensitive Unicode Levenshtein distance to their short or qualified names.
    /// Equal distances use qualified name, then project path order. Revision reads
    /// use that revision's declarations. A `global` lookup carries no alternatives;
    /// an `all` lookup proposes project declarations alone. If complete closest ranking
    /// exceeds `search.symbol_alternatives_work`, alternatives are empty and `detail`
    /// carries the registered failure's message, recovery action, and observed work.
    SymbolNotFound {
        /// The declaration name the caller requested.
        #[schemars(length(min = 1, max = 4096))]
        name: String,
        /// Project declaration identities the caller can use to select another name.
        #[schemars(length(max = 3))]
        alternatives: Vec<SymbolFqdn>,
        /// Why closest declarations could not be selected within the work bound.
        /// Absent when every selected declaration was compared or scope is `global`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(length(max = 4096))]
        detail: Option<String>,
    },
    /// Documentation collection or excerpt output omitted part of a selected source.
    Documentation {
        /// Bounded source identity, stage, failure label, and omitted count.
        warning: crate::documentation::DocumentationWarning,
    },
    /// The documentation this read projects onto crossed a bound, so no documentation
    /// block joins the answer: declarations and files answer as they would without it.
    /// The condition holds until the documentation it names changes.
    DocumentationUnavailable {
        /// Which documentation was left out and the bound it crossed - prose for a
        /// reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// The answer was computed from an index that lags the tree the read captured. Facts
    /// derived from the index may miss the newest writes; the revisions state which two
    /// trees disagree. When the two revisions are equal, only the configuration file
    /// moved, and `detail` says so.
    StaleIndex {
        /// Tree revision the published index covers.
        index_tree_revision: TreeRevision,
        /// Tree revision the captured tree publishes as: the next serial after
        /// `index_tree_revision` when a file moved.
        captured_tree_revision: TreeRevision,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// The vector ranking holds no vectors for the tree this read captured, so the answer
    /// was ranked lexically alone. The pass over that tree is still running, or the tree
    /// was published after the corpus the ranking holds was described. `prepared` and
    /// `total` state how far the ranking has got for the captured tree, and `ready_in` is
    /// derived from workspace size and embedding progress.
    VectorIndexPreparing {
        /// Declarations of the captured tree that already carry a vector.
        prepared: u64,
        /// Declarations the set being embedded holds.
        total: u64,
        /// Estimated wait before the vector ranking joins an answer, not a measurement
        /// of this machine. A caller may report it and must not schedule against it.
        ready_in: Duration,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// The local index is still preparing selected workspace files. The answer covers only
    /// files whose capture and analysis have finished; `total` is absent until discovery ends.
    LocalIndexPreparing {
        /// Selected workspace files whose capture and analysis have finished.
        #[schemars(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]
        prepared: u64,
        /// Selected workspace files, once discovery has finished.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]
        total: Option<u64>,
        /// Estimated wait before local preparation finishes. No estimate is available yet.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ready_in: Option<Duration>,
        /// Why the local index is preparing - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// The query requires a local symbol inventory that the server does not offer.
    /// Use `SERVICE :search` to select package facts.
    LocalSymbolInventoryUnavailable,
    /// The vector ranking will not answer for the life of this server, so every answer
    /// is ranked lexically alone. No retry is coming: fix the `[search.vector]`
    /// configuration and start the server again.
    VectorRankingUnavailable {
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// The full-text tier did not rank this answer, so it came from identifier matching
    /// alone: a query phrased as prose finds nothing. The tier is still committing the
    /// captured tree, missed a commit, holds no indexed tree, failed to load, got no
    /// database connection within `[search] busy_timeout`, or still answers for a newer
    /// publication after the request's capture attempts; `detail` names which, and what
    /// clears it.
    LexicalRankingUnavailable {
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// The query carried more terms and quoted phrases than `terms_max`, so the server
    /// dropped the shortest unquoted terms and ranked the answer by the rest. Every
    /// quoted phrase is kept. Shorten `query`, or quote the terms that must be matched.
    QueryNarrowed {
        /// Terms and quoted phrases the query was cut to: the server's bound on one
        /// parsed query.
        terms_max: u64,
    },
    /// The lexical ranking stopped at `matches_max` units; hits past it never reached the
    /// page, whatever `paths` selects. Narrow `query`.
    LexicalRankingTruncated {
        /// Units the ranking stopped at: the server's bound on one lexical ranking.
        matches_max: u64,
    },
    /// The server reached `results_max`, its result bound, before ordering and paging:
    /// what the bound cut never reaches any page, and `pages` counts only what fit.
    /// The bound cuts the ranked candidates and the hit set alike. The warning means the
    /// bound was reached; a set of exactly `results_max` hits carries it too. Narrow
    /// `query` or `paths`.
    ResultsTruncated {
        /// The bound the read stopped at: the server's limit on both the candidates one
        /// read ranks and the hits it returns.
        results_max: u64,
    },
    /// A file held more matches of `pattern` than `matches_per_file`, so its later matches
    /// are missing from this answer while every other file answers in full. `files` names
    /// the cut files in project-path order, at most `SOURCE_WARNINGS_MAX` of them. Narrow
    /// `pattern` or `paths`, or raise the `[search]` key `pattern_matches_per_file`.
    PatternMatchesTruncated {
        /// Matches one file contributes at most: the server's bound on one file's matches.
        matches_per_file: u64,
        /// The files cut at the bound.
        #[schemars(length(max = 8))]
        files: Vec<SourceUnitId>,
    },
    /// The trigram index `pattern` selects its files through lacks rows of stored file
    /// text, and verifying those rows beside the selected ones would pass the `[search]`
    /// key `pattern_candidate_rows` or `pattern_verified_size`, so the answer covers the
    /// rows the index holds and a match in the other rows is missing from it. The server
    /// indexes those rows in the background after each write; `prepared` and `total` state
    /// how far it has got. Resend the request once the index has caught up.
    PatternIndexPreparing {
        /// Rows of stored file text the trigram index holds: one per file, or one per
        /// chunk of a file split under `[search.text]`.
        prepared: u64,
        /// Rows of stored file text the store holds.
        total: u64,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// A file answers nothing from its bytes. Either the index left the claimed file out -
    /// its bytes are not valid UTF-8, or, for a file the request names through
    /// `paths.force_include` or a comparison, it crosses a per-file bound - so it answers no
    /// search or lookup, and addressing it directly still refuses `content_unavailable`;
    /// or a comparison against the working tree read the changed file in no working form -
    /// its attributes name a `filter` driver or a UTF-16 `working-tree-encoding` - so it
    /// answers changed with no declarations. Every other file in the workspace stays
    /// available. At most `SOURCE_WARNINGS_MAX` of this warning name a file, in
    /// project-path order; when more files are named, one more carries no `unit` and
    /// counts the rest. A file a bound left out is outside the indexed set, as a file the
    /// source policy excludes is, so no other answer names it. `rift server logs` records the
    /// files the index left out, and `paths` narrows a comparison onto the others.
    SourceUnavailable {
        /// The file the warning names. Absent on the one warning that counts the files
        /// past `SOURCE_WARNINGS_MAX`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        unit: Option<SourceUnitId>,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// Text files past `[search.text] max_chunk` are left out of the text index under the
    /// key `large_files = "skip"`, so no hit answers from their text; `skipped` counts the
    /// ones the request's `paths` reach. A declaration such a file holds still answers.
    /// Setting `large_files` to `split` indexes them in chunks.
    LargeFileSkipped {
        /// The files past `max_chunk` the request's `paths` reach.
        skipped: u64,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// Files past `[providers.syntax] max_file` are held as text the syntax provider does
    /// not parse: their text answers `search`, and none of their declarations were
    /// extracted, so no symbol hit and no `symbols` answer comes from them. `files`
    /// names them in project-path order, at most `SOURCE_WARNINGS_MAX` of them. An answer
    /// carries it only for files the request names through `paths.force_include` or a
    /// comparison; `rift server logs` records every other such file. Raising `max_file`
    /// parses them.
    LargeFileUnparsed {
        /// The files held as text alone.
        #[schemars(length(max = 8))]
        files: Vec<SourceUnitId>,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// A lockfile the request's `paths.include` selects is left out of search, so no hit
    /// answers from it; `rift://map` still carries the versions it pins. Naming the file
    /// in `paths.force_include` searches it for one request, and removing its name from
    /// the `[search.text]` key `excluded_lockfiles` indexes it. One warning names every
    /// such file, in project-path order, at most `SOURCE_WARNINGS_MAX` of them.
    LockfileExcluded {
        /// The selected lockfiles search leaves out.
        #[schemars(length(max = 8))]
        files: Vec<SourceUnitId>,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// Contributions selected for one symbol's presentation disagree on at least one
    /// field. The answer carries what normalization selected.
    SymbolDisagreement {
        /// The symbol whose presentation facts disagree.
        symbol: SymbolFqdn,
        /// Providers whose Contribution carries a differing value for at least one
        /// presentation field, sorted and deduplicated.
        #[schemars(length(min = 1))]
        providers: Vec<String>,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// A traversal walk stopped at its symbol bound before exhausting the reachable graph,
    /// so hits reachable beyond the bound are missing from this answer. Narrow the walk -
    /// a tighter `kinds` list, a smaller `depth`, or a less-connected seed - to fit it
    /// under the bound.
    TraversalTruncated {
        /// Symbols the walk visited before it stopped, equal to the bound it hit.
        visited: u64,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// Part of the edge coverage the read asked for is missing: no lane populates it, so
    /// the walk had nothing to follow there whatever the graph holds, or static analysis
    /// left sites whose targets it could not name, such as a dependency or standard-library
    /// namespace it did not find. The warning states that coverage is absent; it never states
    /// that the seed has no such neighbor. An empty answer carrying it means the read could
    /// not see those edges; an empty answer without it means the read ran and the seed has
    /// no neighbor under the request.
    EdgeCoverageMissing {
        /// The requested kinds no lane populates, in the request's own order,
        /// deduplicated. Absent when every requested kind has a lane.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        kinds: Vec<EdgeKind>,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// A language engine serves the seed's language, and this read carries none of its
    /// edges: the engine answered about bytes the served revision does not carry, answered
    /// more than the walk's symbol bound holds, was still analyzing when
    /// `[server] readiness_timeout` was spent, or a whole-inventory query selected more
    /// declarations than the engine requests one query sends. The indexed edges stand; whatever
    /// the engine resolves on top of them is missing. The warning states that an engine's
    /// analysis is absent from this answer; it never states that the seed has no such
    /// neighbor. An engine still analyzing keeps loading, and a later read, served from a
    /// revision the engine has caught up with or sent once it reads ready, carries the
    /// engine's edges again.
    EngineAnalysisUnavailable {
        /// The seed declaration's language, whose engine's answer was dropped.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<Language>,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// An outgoing walk dropped its edges to callees it named no declaration for. The
    /// language engine's call hierarchy named each in a file outside the project and every
    /// installed package the workspace's dependencies name, or in a package or standard
    /// library file where the global index answered no declaration at the callee's
    /// position. Every package callee drops when the global API is off or did not answer,
    /// and the answer then carries the global warning naming why. Every other edge stands.
    /// The warning states that edges are missing from this answer; it never states that
    /// the seed calls nothing more.
    CalleesDropped {
        /// Edges the walk dropped over every depth, one per call the engine named.
        callees: u64,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// The walk took a language engine's answer without progress evidence that the engine
    /// had settled: it announced no work since it started or was last told of a changed
    /// file, and stayed quiet past its `settle_delay`. The answer stands. An engine that
    /// recomputes without announcing work may have answered before it read that change, and
    /// a later read meets it settled.
    EngineReadinessUnconfirmed {
        /// The engines the walk took unconfirmed, by accepted process key, sorted. Inline
        /// processes use the exact language identity segment.
        #[schemars(length(min = 1))]
        processes: Vec<String>,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// The history store the server fills in the background has not analyzed every commit
    /// `[providers.history]` selects, so a commit search answers from the `analyzed` ones
    /// alone and a commit the store has not reached answers nothing. The fill runs newest
    /// first and continues without a request; a later search answers the rest.
    HistoryStoreFilling {
        /// Commits the history store holds of the ones its latest fill selects.
        analyzed: u64,
        /// Commits the history store's latest fill selects.
        total: u64,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// The comparison reached `paths_max` changed paths and stopped there, so declarations
    /// in the changed paths past it are missing from this answer. Narrow the comparison
    /// with `paths`, or name two sides that differ in fewer files.
    ChangeTruncated {
        /// Changed paths the comparison stopped at, equal to the bound it reached.
        paths_max: u64,
        /// Why the warning was raised - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// Global access is disabled under `[global] enabled = false`, so the answer carries no
    /// package facts.
    GlobalAccessDisabled,
    /// The global API could not answer, so the answer carries no package facts.
    GlobalApiUnavailable {
        /// Bounded class of the global API failure.
        failure_class: GlobalFailureClass,
    },
    /// The global API advertised a publication the client cannot read, so the answer
    /// carries no package facts.
    GlobalPublicationIncompatible {
        /// Bounded class of the incompatible publication.
        failure_class: GlobalFailureClass,
    },
    /// The global API returned an invalid or truncated response, so the answer carries no
    /// package facts.
    GlobalResponseInvalid {
        /// Bounded class of the invalid response.
        failure_class: GlobalFailureClass,
    },
    /// The global package page carried a bounded condition while its items remained valid.
    /// `warning_code` identifies the condition and `detail` carries its bounded explanation.
    /// `feature_unavailable` names a feature the global API does not advertise, such as
    /// `patterns` for a `pattern` search, and the answer then carries the project hits alone.
    GlobalPageWarning {
        /// Stable condition code returned by the global package service, or
        /// `feature_unavailable` for a feature it does not advertise.
        warning_code: GlobalPageWarningCode,
        /// Optional bounded explanation returned by the global package service, or the
        /// feature it does not advertise.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(length(max = 12_431))]
        detail: Option<String>,
    },
    /// The global publication holds no release of an exact package the dependency
    /// context names, so nothing answers for it. At most `DEPENDENCY_WARNINGS_MAX` package
    /// and dependency-context warnings ride one answer.
    PackageAbsent {
        /// The exact package absent from the global publication.
        package: PackageIdentity,
    },
    /// The global publication holds no release a declared requirement admits, so nothing
    /// answers for it. At most `DEPENDENCY_WARNINGS_MAX` package and dependency-context
    /// warnings ride one answer.
    PackageRequirementAbsent {
        /// The declared requirement absent from the global publication.
        entry: crate::dependencies::PackageContextEntry,
    },
    /// The global publication holds no release at the exact version the dependency context
    /// names, or none inside the range a declared requirement states, so the collected
    /// release nearest it answers in its place: the package facts for `entry` come from
    /// `package`. At most `DEPENDENCY_WARNINGS_MAX` package and dependency-context warnings
    /// ride one answer.
    PackageSubstituted {
        /// The dependency context entry, as the workspace's manifests and lockfiles state it.
        entry: crate::dependencies::PackageContextEntry,
        /// The collected release that answers for `entry`.
        package: PackageIdentity,
    },
    /// The dependency context names a package no public registry serves: a path outside
    /// the workspace, a git repository, a private registry, or a URL. No global package
    /// index answers for it, and `reason` names the capability Rift does not have yet. At
    /// most `DEPENDENCY_WARNINGS_MAX` package and dependency-context warnings ride one
    /// answer.
    PackageUnavailable {
        /// The dependency context entry, as the workspace's manifests and lockfiles state
        /// it; its `availability` names the kind.
        entry: crate::dependencies::PackageContextEntry,
        /// Why no global package index answers for the entry, for a reader.
        #[schemars(length(max = 4096))]
        reason: String,
    },
    /// One resolver or standard library probe read less than the workspace states, or the
    /// context passed the bound on the entries one read carries, the smaller of the
    /// server's own and the one the global API advertises, and its entries sorted last left:
    /// every held entry before any the request's `packages` names. The dependency context
    /// may then miss packages or name a standard library by its static reading. Rides only an answer whose `scope`
    /// reaches packages; at most `DEPENDENCY_WARNINGS_MAX` package and dependency-context
    /// warnings ride one answer, this one first, in resolver order.
    PackageContextDegraded {
        /// What degraded: a resolver by its manager name, `cargo`, `uv`, `npm`, or `bun`, a
        /// standard library entry, `stdlib/rust`, `stdlib/node`, or `stdlib/python`, or the
        /// package manager whose held or requested entries left past the entry bound, such
        /// as `pypi`.
        #[schemars(length(max = 128))]
        resolver: String,
        /// What the resolver could not do - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        reason: String,
    },
}

/// Bounded classes a global API failure can carry in a read warning.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum GlobalFailureClass {
    /// The endpoint could not accept a connection.
    Connection,
    /// The operation exceeded its time bound.
    Timeout,
    /// Bounded retry attempts ended without a valid response.
    RetryExhausted,
    /// The endpoint rejected credentials or access.
    Authentication,
    /// Credential configuration prevented a request.
    CredentialConfiguration,
    /// The endpoint returned a non-success status.
    NonSuccessResponse,
    /// The response did not satisfy its wire fields.
    InvalidResponse,
    /// The response exceeded its byte or item bound.
    ResponseTruncated,
    /// The publication format was not supported.
    PublicationFormat,
    /// The response named an unsupported corpus revision.
    CorpusRevision,
    /// The response omitted a required field set.
    RequiredFieldSet,
}

/// Stable conditions a global package page can report while returning valid items.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum GlobalPageWarningCode {
    /// The service narrowed a query before ranking.
    QueryNarrowed,
    /// The service omitted source content at its source bound.
    SourceTruncated,
    /// The publication changed while pages were assembled.
    PublicationChanged,
    /// A requested feature was unavailable.
    FeatureUnavailable,
    /// The service stopped before its result bound.
    ResultTruncated,
    /// The service returned a code this client does not know.
    Unknown,
}

/// One named part of a syntax element. A language marks these out inside a declaration, so an
/// operation can address the body of a function without addressing its documentation.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RegionRole {
    /// The stretch that best identifies the syntax element when presented.
    Selection,
    /// The name being declared.
    Name,
    /// The declaration up to where the body starts.
    Header,
    /// The implementation, without documentation or header.
    Body,
    /// The interior of the syntax element without its delimiters.
    Content,
    /// The doc comment attached to the declaration.
    Documentation,
    /// The full extent including what surrounds the syntax element proper.
    Enclosing,
}

/// One directed edge between two symbols. Its occurrence is where it was read from, and its
/// derivation is how much the provider knew when it was read.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
#[schemars(transform = schema::declare_edge_empty_defaults)]
pub struct Edge {
    /// The symbol the edge starts at.
    pub from: SymbolFqdn,
    /// What the edge is in this provider's vocabulary, such as `import`, `use`, or
    /// `implements`.
    pub kind: ExactKind,
    /// Portable classification, so a query for `imports` finds local kinds such as `import`
    /// and `use` alike.
    #[schemars(length(min = 1))]
    pub kinds: Vec<EdgeKind>,
    /// The symbol the edge points at. One Rift cannot read carries the `external` origin;
    /// the edge is the same either way.
    pub to: SymbolFqdn,
    /// Exact physical occurrence when this edge was read from source, independent of
    /// whether the provider supplied a source syntax element.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<SourceUnitSpan>,
    /// The exact target facet established by the resolver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_facet: Option<SourceUnitSpan>,
    /// The package or runtime release selected for the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_revision: Option<crate::revision::Revision>,
    /// Sorted analyses that produced this edge, present when `include.providers` is `true`.
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub providers: std::collections::BTreeSet<EdgeProvider>,
    /// How this edge was established.
    pub derivation: EdgeDerivation,
    /// How likely a `heuristic` edge is to hold, from 0 to 1. Absent for any other
    /// derivation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 1))]
    pub confidence: Option<f64>,
    /// The external producer that emitted the edge, named by a package publication that
    /// carries its facts. Absent for an edge Rift's own analysis produced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<crate::producer::FactProducer>,
    /// Edge facts the model has no field for, namespaced by the provider that emitted them.
    /// Absent when empty.
    #[serde(default, skip_serializing_if = "Extensions::is_empty")]
    pub extensions: Extensions,
}

/// Which analysis produced an edge.
#[derive(
    Clone,
    Copy,
    Debug,
    Deserialize,
    Eq,
    JsonSchema,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    strum::AsRefStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum EdgeProvider {
    /// A language engine embedded in Rift, such as ty.
    Engine,
    /// A language server reached through LSP.
    Lsp,
    /// Static analysis captured into the index.
    Static,
}

/// How this edge was established. Every edge reaches Rift from a provider, and this field
/// records whether the provider resolved the edge semantically, read it from syntax, or
/// inferred it.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum EdgeDerivation {
    /// The provider resolved the edge semantically, so a consumer may act on it directly.
    Resolution,
    /// The edge was read from syntax alone, without semantic resolution.
    Syntax,
    /// The edge is a guess, qualified by `confidence`.
    Heuristic,
}

/// One portable category an edge falls into. The local kinds `import` and `use` can share
/// the `imports` kind, which lets one query cross languages.
#[derive(
    Clone,
    Copy,
    Debug,
    Deserialize,
    Eq,
    JsonSchema,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    strum::AsRefStr,
    strum::IntoStaticStr,
    strum::VariantArray,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum EdgeKind {
    /// The source contains the target within its scope.
    Contains,
    /// The source declares the target.
    Declares,
    /// The source adds to a declaration made elsewhere.
    Augments,
    /// The source mentions the target.
    References,
    /// The source invokes the target.
    Calls,
    /// The source creates an instance of the target.
    Constructs,
    /// The source reads the target's value.
    Reads,
    /// The source assigns to the target.
    Writes,
    /// The source brings the target into scope.
    Imports,
    /// The source exposes the target outside its unit.
    Exports,
    /// The source inherits from the target.
    Extends,
    /// The source fulfils the target's interface.
    Implements,
    /// The source is typed by the target.
    HasType,
    /// The source replaces the target inherited from a supertype.
    Overrides,
    /// The source is another name for the target.
    Aliases,
    /// The source produces the target as generated code.
    Generates,
    /// The source requires the target to build or run.
    DependsOn,
    /// The source carries the target as an annotation.
    AnnotatedBy,
    /// The source can raise the target.
    Throws,
    /// The source handles the target when raised.
    Catches,
    /// The source's type parameter is constrained by the target.
    BoundedBy,
    /// The source applies concrete arguments to the generic target.
    Instantiates,
    /// The source is a specialization of the generic target.
    Specializes,
    /// The source and target are separately dispatched forms of one name.
    Overloads,
    /// The source incorporates the target as a mixin.
    MixesIn,
    /// The source embeds the target within its own definition.
    Embeds,
    /// The source exercises the target as a test.
    Tests,
    /// The source supplies configuration for the target.
    Configures,
    /// The source binds a name or value to the target.
    Binds,
}

/// Longest revision spelling the wire accepts, in bytes; the accepted charset is ASCII, so
/// the schema's `maxLength` counts the same units.
pub const REVISION_ID_BYTES_MAX: usize = 128;

/// Identity of one revision in the workspace's version-control history, spelled the way the
/// version-control system spells it: a branch, tag, or commit id, optionally followed by
/// ancestry suffixes, such as `HEAD~2` for the second first-parent ancestor or `main^2` for
/// the second parent. Rift carries it opaquely and never orders two revisions by comparing
/// their identifiers.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
#[schemars(transparent)]
pub struct RevisionId(
    #[schemars(example = &"main")]
    #[schemars(length(min = 1, max = 128))]
    #[schemars(regex(pattern = r"^[A-Za-z0-9._/-]+(?:[~^][0-9]*)*$"))]
    pub String,
);

impl RevisionId {
    /// Classifies this spelling against the charset and length its schema advertises.
    /// `schemars` regexes are declarative only - nothing enforces them at
    /// deserialization - so every acceptance point calls this before the spelling
    /// reaches revision resolution.
    #[must_use]
    pub fn violation(&self) -> Option<RevisionIdViolation> {
        revision_id_violation(&self.0)
    }
}

/// Reason a revision spelling breaks the contract [`RevisionId`]'s schema advertises.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RevisionIdViolation {
    /// The spelling is empty.
    Empty,
    /// The spelling is longer than [`REVISION_ID_BYTES_MAX`] bytes.
    TooLong,
    /// The spelling carries a byte outside `A-Z a-z 0-9 . _ / - ~ ^`.
    CharsetForbidden,
    /// An ancestry suffix follows no name, or a `~` or `^` is followed by something other
    /// than digits or another suffix, as in `~1` or `HEAD~1/src`.
    AncestryInvalid,
}

impl RevisionIdViolation {
    /// This violation's wire spelling, equal to its `Serialize` output.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::TooLong => "too_long",
            Self::CharsetForbidden => "charset_forbidden",
            Self::AncestryInvalid => "ancestry_invalid",
        }
    }
}

/// Classifies one revision spelling against the rules [`RevisionId`]'s schema advertises.
/// Arms are ordered by precedence: the first matching rule names the violation.
fn revision_id_violation(value: &str) -> Option<RevisionIdViolation> {
    let name_byte =
        |byte: &u8| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-');
    let accepted = |byte: &u8| name_byte(byte) || ANCESTRY_MARKERS.contains(byte);
    let name_end = value
        .bytes()
        .position(|byte| ANCESTRY_MARKERS.contains(&byte))
        .unwrap_or(value.len());
    let (name, ancestry) = value.as_bytes().split_at(name_end);
    let ancestry_accepted = ancestry
        .iter()
        .all(|byte| byte.is_ascii_digit() || ANCESTRY_MARKERS.contains(byte));
    match value.as_bytes() {
        [] => Some(RevisionIdViolation::Empty),
        bytes if bytes.len() > REVISION_ID_BYTES_MAX => Some(RevisionIdViolation::TooLong),
        bytes if !bytes.iter().all(accepted) => Some(RevisionIdViolation::CharsetForbidden),
        _ if name.is_empty() || !ancestry_accepted => Some(RevisionIdViolation::AncestryInvalid),
        _ => None,
    }
}

/// The bytes that open an ancestry suffix on a revision name: `~` walks first parents and
/// `^` picks a parent, each optionally followed by a count.
const ANCESTRY_MARKERS: [u8; 2] = *b"~^";

/// Which corpus a read searches. The names identify logical corpora, not storage
/// locations: `global` reaches collected package and runtime facts selected by the dependency context.
/// A `local@name` scope selects an extra project accepted by the current connection.
/// A `local:name` scope selects a profile defined in the root configuration.
/// A `local@name:profile` scope selects a profile defined in the root configuration of
/// that extra project.
#[derive(Clone, Debug, Default, Eq, Ord, PartialEq, PartialOrd)]
pub enum SearchScope {
    /// The project tree the server serves.
    #[default]
    Local,
    /// Collected package and runtime facts selected by the dependency context.
    Global,
    /// The primary project, configured profiles, accepted extra projects with their profiles,
    /// and global facts, merged by rank.
    All,
    /// One extra project accepted by the current connection.
    NamedLocal {
        /// Accepted registration name.
        name: String,
    },
    /// One profile defined in the root workspace configuration.
    ProfileLocal {
        /// Accepted profile name.
        name: String,
    },
    /// One profile defined in the root configuration of an extra project.
    NamedProfileLocal {
        /// Accepted registration name of the extra project.
        project: String,
        /// Profile name defined in that project's root configuration.
        name: String,
    },
}

impl SearchScope {
    /// The project namespace this scope selects, absent for the primary project, `global`, and `all`.
    #[must_use]
    pub fn project_namespace(&self) -> Option<crate::identity::SymbolNamespace> {
        match self {
            Self::NamedLocal { name } => {
                Some(crate::identity::SymbolNamespace::NamedLocal { name: name.clone() })
            }
            Self::ProfileLocal { name } => {
                Some(crate::identity::SymbolNamespace::ProfileLocal { name: name.clone() })
            }
            Self::NamedProfileLocal { project, name } => {
                Some(crate::identity::SymbolNamespace::NamedProfileLocal {
                    project: project.clone(),
                    name: name.clone(),
                })
            }
            Self::Local | Self::Global | Self::All => None,
        }
    }

    /// Whether this scope searches one project tree alone.
    #[must_use]
    pub const fn is_project(&self) -> bool {
        matches!(
            self,
            Self::Local
                | Self::NamedLocal { .. }
                | Self::ProfileLocal { .. }
                | Self::NamedProfileLocal { .. }
        )
    }
}

impl Serialize for SearchScope {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let scope = match (self, self.project_namespace()) {
            (_, Some(owner)) => owner.local_scope().map_err(serde::ser::Error::custom)?,
            (Self::Global, None) => "global".to_owned(),
            (Self::All, None) => "all".to_owned(),
            (_, None) => "local".to_owned(),
        };
        serializer.serialize_str(&scope)
    }
}

impl<'de> Deserialize<'de> for SearchScope {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        match value.as_str() {
            "global" => Ok(Self::Global),
            "all" => Ok(Self::All),
            _ => {
                let owner =
                    crate::identity::parse_local_scope(&value).map_err(serde::de::Error::custom)?;
                Ok(match owner {
                    crate::identity::SymbolNamespace::NamedLocal { name } => {
                        Self::NamedLocal { name }
                    }
                    crate::identity::SymbolNamespace::ProfileLocal { name } => {
                        Self::ProfileLocal { name }
                    }
                    crate::identity::SymbolNamespace::NamedProfileLocal { project, name } => {
                        Self::NamedProfileLocal { project, name }
                    }
                    _ => Self::Local,
                })
            }
        }
    }
}

impl JsonSchema for SearchScope {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SearchScope".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> Schema {
        schemars::json_schema!({
            "type": "string",
            "maxLength": crate::identity::SYMBOL_FQDN_BYTES_MAX,
            "anyOf": [
                {"enum": ["local", "global", "all"]},
                {
                    "pattern": crate::identity::LOCAL_SCOPE_PATTERN,
                    "not": {"pattern": crate::identity::LOCAL_SCOPE_RESERVED_PATTERN}
                }
            ],
            "description": "Which corpus a read searches. local@name selects an accepted extra project; local:name selects a root-defined profile; local@name:profile selects a profile defined by that extra project."
        })
    }
}

/// How much a `Diagnostic` matters, in the provider's own judgement. Providers map their
/// toolchain's own levels onto these four, so a caller can drop everything below `warning`
/// without knowing which language produced it.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// The provider judges the code wrong.
    Error,
    /// Suspect but not necessarily wrong.
    Warning,
    /// Informational, with nothing to fix.
    Info,
    /// A gentle suggestion a consumer may hide.
    Hint,
}

/// One callable form of a symbol: the text it renders as, the symbols that text points at,
/// and its structure. Overloads are separate entries.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[schemars(transform = schema::declare_signature_empty_defaults)]
pub struct Signature {
    /// The signature as a reader sees it, in the language's own syntax.
    pub display: String,
    /// Symbols named inside `display`, each with the byte range of `display` that names it,
    /// so a renderer can turn the rendered text into links. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<SignatureLink>,
    /// The language whose syntax `display` is written in.
    pub language: Language,
    /// The implicit first parameter - `self`, `this`. Absent for a free function, and for
    /// languages that have no such thing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receiver: Option<Parameter>,
    /// Declared parameters, in source order. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parameters: Vec<Parameter>,
    /// What the call yields, absent when empty. An array because a language may return
    /// several values, and because a declared and an inferred return are separate
    /// bindings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub returns: Vec<TypeBinding>,
    /// The generic parameters this form declares, each as the symbol that declares it.
    /// Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub type_parameters: Vec<SymbolFqdn>,
    /// Types this form declares it can raise. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub throws: Vec<TypeExpression>,
    /// Effect keywords the declaration carries, in the language's own words: `async`,
    /// `unsafe`, `pure`. The spelling is preserved and never mapped onto a portable
    /// meaning; absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effects: Vec<String>,
    /// Signature facts the model has no field for, namespaced by the provider that emitted
    /// them. Absent when empty.
    #[serde(default, skip_serializing_if = "Extensions::is_empty")]
    pub extensions: Extensions,
}

/// One symbol named inside a rendered signature, with the byte range of that rendering which
/// names it.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct SignatureLink {
    /// Offsets into the rendered string in `Signature.display`.
    pub range: TextRange,
    /// The symbol that stretch of text names.
    pub symbol: SymbolFqdn,
}

/// A copy of source from the catalog. The unit may belong to the project, a dependency, or
/// the standard library; the excerpt preserves bytes as they were when the answer was
/// produced.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceExcerpt {
    /// The source unit and byte range the text was taken from.
    pub span: SourceUnitSpan,
    /// The source bytes returned by the request.
    pub text: String,
}

/// How source or a declaration came to exist.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// A person wrote it.
    Authored,
    /// A tool produced it from other source.
    Generated,
    /// The provider minted it without any source text.
    Synthetic,
}

/// Where source belongs. Package ownership is separate from whether source was authored or
/// generated. `rift-core`'s `ContributionOrigin` carries this exact type as its own
/// working representation; no served tool schema reaches it, so it carries no wire
/// examples of its own - [`SourceLocationKind`] is what a caller reads on `SymbolOrigin`.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", deny_unknown_fields, rename_all = "snake_case")]
pub enum SourceLocation {
    /// Source owned by the current workspace.
    Project {
        /// Local package that owns the source, or absent when no package manifest assigns
        /// one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        package: Option<PackageIdentity>,
    },
    /// Source owned by one resolved dependency.
    Dependency {
        /// Resolved dependency that owns the source.
        package: PackageIdentity,
    },
    /// Source installed with the language toolchain.
    Stdlib {
        /// Exact owning runtime or compiler, absent when accepted evidence does not name a release.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        runtime: Option<RuntimeIdentity>,
    },
    /// Source outside the project, dependency graph, and standard library.
    External {},
}

/// Which of the four places a declaration's source belongs, on `SymbolOrigin`. Package
/// ownership is the separate `package` field: a `project` declaration can carry one too,
/// and `dependency` always does.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SourceLocationKind {
    /// Owned by the current workspace.
    Project,
    /// Owned by one resolved dependency. The ECMAScript built-ins, such as `Array`, belong
    /// to the npm `typescript` package, whose `lib.*.d.ts` files declare them.
    Dependency,
    /// Installed with the language toolchain: `stdlib/rust`, `stdlib/node`, or
    /// `stdlib/python`.
    Stdlib,
    /// Outside the project, dependency graph, and standard library.
    External,
}

/// A byte range of one file.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceSpan {
    /// Which file the offsets are into.
    pub unit: SourceUnitId,
    /// The bytes, as offsets into that file.
    pub range: TextRange,
}

/// Identity of one physical source unit: its defining package or runtime owner and original
/// root-relative path, or its source resolver and canonical unit key. Project sources use
/// `rift://source/project/src/lib.rs`. The codec validates ownership, UTF-8, relative paths
/// and canonical percent-encoding before lookup. Content digests remain separate from source
/// addresses.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct SourceUnitId(pub String);

impl JsonSchema for SourceUnitId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "SourceUnitId".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": 17,
            "maxLength": crate::identity::SYMBOL_FQDN_BYTES_MAX,
            "pattern": crate::identity::SOURCE_UNIT_ID_PATTERN,
            "if": {"pattern": "^rift://source/(?:cargo|npm|pypi|stdlib)/"},
            "then": {"pattern": crate::identity::RELEASED_SOURCE_UNIT_ID_PATTERN},
            "else": {"pattern": crate::identity::GENERIC_SOURCE_UNIT_ID_PATTERN},
            "not": {"anyOf": [
                {"pattern": "/\\.{1,2}(?:/|$)"},
                {"pattern": "^rift://source/[^/]+/[A-Za-z]:"},
                {"pattern": "^rift://source/(?:cargo|pypi)/[^/]*@"},
                {"pattern": "^rift://source/npm/(?:@[^/]+/)?[^/]+@[^/]+/~/"},
                {"pattern": crate::identity::RELEASED_SOURCE_DRIVE_PATTERN}
            ]},
            "description": "Physical source identity with a package or runtime namespace, or a source resolver and canonical unit key. A released source uses `/~/` before its root-relative path. The reader selects revision and origin separately.",
            "examples": [
                "rift://source/project/src/lib.rs",
                "rift://source/npm/@types/node/~/fs.d.ts",
                "rift://source/stdlib/cpython/~/Lib/sys.py"
            ]
        })
    }
}

impl SourceUnitId {
    /// Accepts one canonical physical source identity.
    ///
    /// # Errors
    /// Returns a violation for malformed ownership, paths, UTF-8 or encoding.
    pub fn parse(value: &str) -> Result<Self, rift_error::RiftError> {
        crate::identity::parse_source_unit_identity(value)?;
        Ok(Self(value.to_owned()))
    }

    /// The source unit of one file of the project tree a read targets, as
    /// `rift://source/project/src/lib.rs`: the path in the canonical source-unit encoding.
    /// It validates nothing; every consumer that accepts a unit decodes it through
    /// [`Self::parse`], which refuses a path no project file can have.
    #[must_use]
    pub fn project(path: &str) -> Self {
        let key = crate::identity::encode_source_unit_key(path);
        Self(format!("{PROJECT_SOURCE_UNIT_PREFIX}{key}"))
    }

    /// The project-relative path of a project source unit; absent for a package, runtime,
    /// or custom resolver unit.
    #[must_use]
    pub fn project_path(&self) -> Option<String> {
        let key = self.0.strip_prefix(PROJECT_SOURCE_UNIT_PREFIX)?;
        crate::identity::decode_source_unit_key(key).ok()
    }

    /// Returns the canonical physical source address.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this canonical physical source identity uses the project resolver.
    #[must_use]
    pub fn is_project(&self) -> bool {
        crate::identity::source_unit_is_project(&self.0).is_ok_and(|project| project)
    }
}

impl<'de> Deserialize<'de> for SourceUnitId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        crate::identity::parse_source_unit_identity(&value).map_err(serde::de::Error::custom)?;
        Ok(Self(value))
    }
}

/// The prefix of every project source unit: the `project` resolver of the tree a read
/// targets.
const PROJECT_SOURCE_UNIT_PREFIX: &str = "rift://source/project/";

/// One byte range in a source-catalog unit.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceUnitSpan {
    /// Source unit containing the bytes.
    pub unit: SourceUnitId,
    /// Half-open UTF-8 byte range in that unit.
    pub range: TextRange,
}

/// Readable Symbol assembled from normalized Contributions. Source structure lives in `SyntaxElement`
/// and is connected through Edge.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[schemars(transform = schema::declare_symbol_empty_defaults)]
pub struct Symbol {
    /// Unique identifier of this Symbol across the whole workspace. Absent for an
    /// unestablished symbol: no accepted evidence, or more than one, established its
    /// identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fqdn: Option<SymbolFqdn>,
    /// Defining registry of a package symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<crate::identity::Registry>,
    /// The language this symbol belongs to.
    pub language: Language,
    /// The human-readable name, as written in the source: `parseConfig`. Rendered
    /// signatures live in `signatures`.
    #[schemars(length(max = 4096))]
    pub name: String,
    /// What this symbol is in the provider's vocabulary, such as `trait`, `function`, or
    /// `table`.
    pub kind: ExactKind,
    /// Portable classification for cross-language queries, absent when empty. The local
    /// kinds `trait` and `interface` can both carry the `type` kind.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<SymbolKind>,
    /// Where the declaration belongs and how it was produced. Absent when it says a
    /// project declaration, authored, with no package - the common case.
    #[serde(
        default = "default_symbol_origin",
        skip_serializing_if = "SymbolOrigin::is_common_default"
    )]
    pub origin: SymbolOrigin,
    /// The symbol this one belongs to - the class that owns a method, the module that owns
    /// a function. Ownership is not lexical: a Go method sits beside its type and a Rust
    /// method inside an `impl` block, both naming the type here; absent at the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<SymbolFqdn>,
    /// Language keywords qualifying the declaration: `export`, `async`, `const`. Absent
    /// when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modifiers: Vec<String>,
    /// How widely the symbol is visible, in the language's own terms - `public`, `private`,
    /// `pub(crate)`. Absent where the language has no such concept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    /// The types this symbol carries, each tagged with the role it plays: a return type, a
    /// field type, a bound. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<TypeBinding>,
    /// One entry per callable form, absent when empty. Where the language dispatches
    /// overloads separately they are separate symbols joined by the `overloads` edge;
    /// several entries here are alternative forms of one dispatch target, as
    /// `typing.overload` writes them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<Signature>,
    /// Doc comments attached to the declaration, with the markup format they were written
    /// in. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub documentation: Vec<Documentation>,
    /// Language-specific facts with no portable equivalent, namespaced by the provider that
    /// emitted them. Absent when empty.
    #[serde(default, skip_serializing_if = "Extensions::is_empty")]
    pub extensions: Extensions,
    /// Whether language semantics confine this symbol to the document that declares it. The
    /// provider classifies locality from its language model; absent when `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub document_local: bool,
}

/// Whether a retained name fits the public character bound, independently of export visibility.
#[must_use]
pub fn symbol_name_is_public(name: &str) -> bool {
    name.chars().take(SYMBOL_NAME_CHARACTERS_MAX + 1).count() <= SYMBOL_NAME_CHARACTERS_MAX
}

/// Whether an original name fits the retained byte bound, including source whitespace.
/// Portable identities apply their separate control-character restriction.
#[must_use]
pub fn symbol_name_is_retained(name: &str, bytes_max: usize) -> bool {
    !name.is_empty()
        && name.len() <= bytes_max
        && !name.chars().any(|character| {
            character.is_control() && !matches!(character, '\t' | '\n' | '\r' | '\u{000c}')
        })
}

impl Symbol {
    /// Whether the name fits the public character bound.
    ///
    /// This checks the name's length independently of the declaration's export visibility.
    /// Package artifacts retain original names under their record byte bounds; public
    /// directories omit objects outside the public character bound.
    #[must_use]
    pub fn name_is_public(&self) -> bool {
        symbol_name_is_public(&self.name)
    }

    /// Whether the original name fits an admitted artifact record's byte bound.
    ///
    /// Artifact callers check the aggregate input bound before parsing and the complete
    /// record bound before restoration. This predicate preserves full names independently
    /// of public character bounds and portable identity admission.
    #[must_use]
    pub fn name_is_retained(&self, bytes_max: usize) -> bool {
        symbol_name_is_retained(&self.name, bytes_max)
    }
}

/// One portable category a symbol falls into, shared across served languages.
/// The language-specific `kind` names the declaration in its provider's vocabulary.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    /// A named scope that groups declarations.
    Namespace,
    /// A compilation or import unit.
    Module,
    /// Names a type.
    Type,
    /// Holds a runtime value.
    Value,
    /// Can be invoked.
    Callable,
    /// Belongs to a containing type.
    Member,
    /// Owns members of its own.
    MemberContainer,
    /// A declared input of a callable.
    Parameter,
    /// A generic parameter a declaration abstracts over.
    TypeParameter,
    /// Instances of it can be created.
    Constructible,
    /// Other types can inherit from it.
    Extensible,
    /// Other types can fulfil it.
    Implementable,
    /// Expands at compile time.
    Macro,
    /// Exercises other code as a test.
    Test,
    /// Decorates other declarations.
    Annotation,
    /// Adds members to a type declared elsewhere.
    Extension,
    /// One case of an enumeration.
    Variant,
    /// A closed set of variants.
    Enumeration,
    /// Another name for an existing symbol.
    Alias,
    /// A member accessed like a field but backed by code.
    Property,
    /// Declared without a complete implementation.
    Abstract,
    /// Creates instances of its container.
    Constructor,
    /// Belongs to the type rather than an instance.
    Static,
    /// Its value can change after initialization.
    Mutable,
    /// Visible outside its declaring scope.
    Public,
    /// Marked as discouraged for new use.
    Deprecated,
    /// Where execution starts.
    Entrypoint,
    /// Invoked through operator syntax.
    Operator,
    /// Runs asynchronously.
    Async,
    /// Yields a sequence of values over time.
    Generator,
}

/// Most declarations one commit may change and still count toward co-change edges. A commit
/// changing more of them, such as a sweeping rename, counts toward none, and
/// [`CoChangeTruncation::commits_past_bound`] counts it.
pub const CO_CHANGE_COMMIT_DECLARATIONS_MAX: usize = 256;

/// Most `co_changes` edges one symbol history answers. The symbols changed in the most shared
/// commits come first; [`CoChangeTruncation::symbols_past_bound`] counts the rest.
pub const CO_CHANGE_SYMBOLS_MAX: usize = 32;

/// One symbol's history as edges from the symbol to the points that touched it. A project
/// symbol's history names commits and the symbols changed beside it: it follows first
/// parents from the served revision, or the selected releases in version order, through the
/// commits the history store holds, and follows the declaration's file across a rename that
/// kept its bytes. It is bounded by `[providers.history] max_revisions` and by a shallow
/// clone's boundary. A package or runtime symbol's history names the collected releases of
/// its namespace that introduced, changed, or removed its declaration, and carries only release
/// edges.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolHistory {
    /// The symbol the history is for.
    pub symbol: SymbolFqdn,
    /// The commit edges newest first, then the `co_changes` edges, most shared commits
    /// first. A package or runtime symbol's release edges come newest release first.
    pub edges: Vec<HistoryEdge>,
    /// Whether the history reached the repository's first commit, or for a package or
    /// runtime symbol the oldest collected release of its namespace. `false` when the
    /// `max_revisions` bound, a shallow clone's boundary, or the oldest selected release
    /// ended it first, or while the history store has not yet analyzed the served
    /// revision, so commits older than the listed ones may have touched the symbol.
    pub complete: bool,
    /// The co-change edges the co-change bounds left out. Absent when they left out none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub co_changes_truncated: Option<CoChangeTruncation>,
}

/// One edge from a symbol in its history. Every commit edge names the commit as a
/// `rift://revision/git/<commit>` revision. Every release edge names the release as a
/// `rift://revision/<authority>/<name>@<version>` or
/// `rift://revision/stdlib/<runtime>@<version>` revision of the symbol's namespace.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "edge", rename_all = "snake_case", deny_unknown_fields)]
pub enum HistoryEdge {
    /// The commit brought the symbol into existence.
    IntroducedIn {
        /// The commit and where the declaration lived in it.
        commit: HistoryCommit,
    },
    /// The commit changed the symbol's declaration in place.
    ChangedIn {
        /// The commit and where the declaration lived in it.
        commit: HistoryCommit,
        /// Which part of the declaration the commit changed.
        change: HistoryChange,
    },
    /// The commit deleted the symbol's declaration.
    RemovedIn {
        /// The commit and where the declaration lived before it.
        commit: HistoryCommit,
    },
    /// The commit moved the symbol's declaration, unchanged, from another path: the file
    /// moved with its bytes kept, or the declaration moved into another file. The
    /// declaration at `from` under the same qualified name is the symbol it was renamed
    /// from.
    RenamedFrom {
        /// The commit and the path it moved the declaration to.
        commit: HistoryCommit,
        /// The path the declaration lived at before the commit.
        from: ProjectPath,
    },
    /// The symbol and `symbol` changed in the same commits, counted over the commits the
    /// history lists.
    CoChanges {
        /// The other symbol, as the served tree identifies it.
        symbol: SymbolFqdn,
        /// How many listed commits changed both symbols.
        commits: u64,
    },
    /// The release brought the symbol into existence: it is the oldest collected release of
    /// the symbol's namespace that declares the symbol.
    IntroducedInRelease {
        /// The release, as a release revision of the symbol's namespace.
        revision: crate::revision::Revision,
    },
    /// The release changed the symbol's declaration from the collected release before it.
    ChangedInRelease {
        /// The release, as a release revision of the symbol's namespace.
        revision: crate::revision::Revision,
        /// Which part of the declaration the release changed.
        change: HistoryChange,
    },
    /// The release deleted the symbol's declaration: the collected release before it
    /// declares the symbol, and this release does not.
    RemovedInRelease {
        /// The release, as a release revision of the symbol's namespace.
        revision: crate::revision::Revision,
    },
}

impl HistoryEdge {
    /// The release a release edge names; absent for a commit or `co_changes` edge.
    #[must_use]
    pub const fn release(&self) -> Option<&crate::revision::Revision> {
        match self {
            Self::IntroducedInRelease { revision }
            | Self::ChangedInRelease { revision, .. }
            | Self::RemovedInRelease { revision } => Some(revision),
            Self::IntroducedIn { .. }
            | Self::ChangedIn { .. }
            | Self::RemovedIn { .. }
            | Self::RenamedFrom { .. }
            | Self::CoChanges { .. } => None,
        }
    }
}

impl SymbolHistory {
    /// Whether this history may answer for `requested`: it names that symbol, a project
    /// symbol's history carries no release edge, and a package or runtime symbol's history
    /// carries only release edges naming releases of the symbol's namespace and no
    /// `co_changes_truncated`.
    #[must_use]
    pub fn is_valid_for(&self, requested: &SymbolFqdn) -> bool {
        let owner = requested.namespace();
        if self.symbol != *requested {
            return false;
        }
        if owner.is_local() {
            return self.edges.iter().all(|edge| edge.release().is_none());
        }
        self.co_changes_truncated.is_none()
            && self.edges.iter().all(|edge| {
                edge.release().is_some_and(|revision| {
                    revision.answers_for_symbol(requested) && revision.release_version().is_some()
                })
            })
    }
}

/// One commit a history edge names, with where the symbol's declaration lived in it.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryCommit {
    /// The commit, as `rift://revision/git/<commit>`.
    pub revision: crate::revision::Revision,
    /// Where the declaration lived at that commit.
    pub path: ProjectPath,
    /// When the commit was committed, as RFC 3339 date-time carrying the recorded offset:
    /// the committer time, not the author time.
    #[schemars(length(max = 64))]
    pub timestamp: String,
    /// The commit's own first summary line, where the version control records one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 4096))]
    pub summary: Option<String>,
    /// Who authored the commit, as the version control records it.
    pub author: CommitAuthor,
}

/// Which part of a declaration a `changed_in` commit or a `changed_in_release` release
/// changed.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum HistoryChange {
    /// The commit changed the declared interface.
    SignatureChanged,
    /// The commit changed the implementation without touching the signature.
    BodyChanged,
    /// The commit changed the annotations on the declaration.
    DecoratorsChanged,
}

/// The co-change edges a symbol history left out, counted per bound.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CoChangeTruncation {
    /// Listed commits that changed too many declarations to count toward any co-change
    /// edge.
    pub commits_past_bound: u64,
    /// Co-changed symbols past the most `co_changes` edges one history answers.
    pub symbols_past_bound: u64,
}

pub use crate::identity::SymbolFqdn;

/// Where a symbol belongs and how its declaration came to exist. Source location and
/// generation are separate: generated code can belong to the project or to a dependency.
/// Absent from `Symbol` entirely when it says a project declaration, authored, with no
/// package.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct SymbolOrigin {
    /// Which of the four places the declaration belongs. Absent exactly when
    /// `source_kind` is `synthetic`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<SourceLocationKind>,
    /// The package that owns the declaration: present for `dependency`, and optionally
    /// for `project`. Absent for `stdlib`, `external`, and a synthetic declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<PackageIdentity>,
    /// Exact runtime or compiler release that owns a standard-library declaration.
    /// Mutually exclusive with `package`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<RuntimeIdentity>,
    /// Whether the declaration is authored, generated, or synthetic.
    pub source_kind: SourceKind,
}

/// `SymbolOrigin`'s wire default: a project declaration, authored, with no package.
/// `Symbol.origin` omits itself from the wire when it equals this value.
fn default_symbol_origin() -> SymbolOrigin {
    SymbolOrigin {
        location: Some(SourceLocationKind::Project),
        package: None,
        runtime: None,
        source_kind: SourceKind::Authored,
    }
}

impl SymbolOrigin {
    /// Whether this is the common case a caller may assume when `Symbol.origin` is
    /// absent: a project declaration, authored, with no package.
    fn is_common_default(&self) -> bool {
        self == &default_symbol_origin()
    }
}

/// The author one revision records, as committed: no `.mailmap` rewrites the name or the
/// address.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CommitAuthor {
    /// The author's name.
    pub name: String,
    /// The author's email address.
    pub email: String,
}

/// What the revision did to the symbol.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SymbolVersionKind {
    /// The revision brought the symbol into existence.
    Introduced,
    /// The revision changed the implementation without touching the signature.
    BodyChanged,
    /// The revision changed the declared interface.
    SignatureChanged,
    /// The revision relocated the declaration to another path.
    Moved,
    /// The revision deleted the declaration.
    Removed,
    /// The revision changed the annotations on the declaration.
    DecoratorsChanged,
}

/// Half-open UTF-8 byte offsets over authoritative UTF-8 source. Every provider converts
/// from whatever its toolchain counts in at its own boundary, so two toolchains' column
/// numbers arrive here on the same scale. No JSON Schema keyword can tie one field to
/// another, so that `end` is never below `start` is asserted by the surface
/// validation tests instead.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize)]
#[schemars(extend("examples" = [
    {
        "start": 0,
        "end": 0
    }
]))]
pub struct TextRange {
    /// First byte of the range, counted from the start of the file.
    #[schemars(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]
    pub start: u64,
    /// One past the last byte. Equal to `start` for an empty range, which is how a position
    /// between two bytes is spelled.
    #[schemars(range(min = 0_u64, max = 9_007_199_254_740_991_u64))]
    pub end: u64,
}

/// One type a symbol carries, together with the role it plays for that symbol.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct TypeBinding {
    /// The role this type plays for the symbol.
    pub role: TypeBindingRole,
    /// Where the type fact came from.
    pub origin: TypeBindingOrigin,
    /// The type itself.
    pub r#type: TypeExpression,
}

/// Where the type fact came from. A declared type and an inferred one can both be present
/// and disagree, which is the interesting case.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TypeBindingOrigin {
    /// Written in the source by the author.
    Declared,
    /// Worked out by the provider from usage.
    Inferred,
    /// Required by the surrounding context.
    Expected,
}

/// What this type is to the symbol that carries it.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TypeBindingRole {
    /// The type of the implicit first parameter.
    Receiver,
    /// The type a parameter accepts.
    Parameter,
    /// The type a call yields.
    Return,
    /// The type a field holds.
    Field,
    /// A constraint on a type parameter.
    Bound,
    /// The type of a collection's entries.
    Element,
    /// The type a map is indexed by.
    Key,
    /// The type of the failure a fallible result carries.
    Error,
    /// The type an alias or wrapper stands for.
    Underlying,
    /// The type a generator produces per step.
    Yielded,
    /// The type awaiting the value resolves to.
    Awaited,
    /// The type that tags which variant a value holds.
    Discriminant,
}

/// How a type is written in the source, plus the symbol that declares it when one does. A
/// type with a declaration resolves to that symbol; a structural type - `string | null`,
/// `{ a: string }` - has the spelling and nothing to resolve to.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[schemars(transform = schema::declare_type_expression_empty_defaults)]
pub struct TypeExpression {
    /// The language the spelling is in, and so which provider produced it.
    pub language: Language,
    /// The type as it is written: `Optional[Config]`, `&mut [u8]`, `string | null`.
    pub source: String,
    /// The symbol that declares this type, where one does. Absent for a structural type,
    /// which has a spelling and nothing to open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<SymbolFqdn>,
    /// Type facts the model has no field for, namespaced by the provider that emitted them.
    /// Absent when empty.
    #[serde(default, skip_serializing_if = "Extensions::is_empty")]
    pub extensions: Extensions,
}

#[cfg(test)]
mod tests {
    use crate::dependencies::{PackageAvailability, PackageContextEntry, PackageSelector};

    use super::{
        Digest, Duration, EdgeKind, GLOBAL_WARNING_DETAIL_CHARS_MAX, GlobalFailureClass,
        GlobalPageWarningCode, LANGUAGE_IDENTITY_PATTERN, Language, PAGE_DEFAULT, PAGE_LIMIT_MAX,
        PackageIdentity, REVISION_ID_BYTES_MAX, ReadWarning, RevisionId, RevisionIdViolation,
        SOURCE_WARNINGS_MAX, SearchScope, SourceUnitId, Symbol, SymbolFqdn, SymbolLookupParams,
    };
    use schemars::schema_for;
    use serde_json::json;
    use strum::VariantArray;

    #[test]
    fn extension_data_is_required_and_carried_by_its_key() {
        let value = serde_json::from_value::<super::ExtensionValue>(serde_json::json!({
            "data": {"precision": "compiler"}
        }))
        .expect("extension data");
        assert_eq!(value.data, serde_json::json!({"precision": "compiler"}));
        assert!(serde_json::from_value::<super::ExtensionValue>(serde_json::json!({})).is_err());
    }

    /// A project file is a source unit of the `project` resolver: its path round-trips through
    /// the source unit codec, and a path no project file can have refuses.
    #[test]
    fn a_project_file_is_a_project_source_unit() {
        let unit = SourceUnitId::project("packages/@scope/caf\u{e9} file.rs");
        assert_eq!(
            unit.as_str(),
            "rift://source/project/packages/@scope/caf%C3%A9%20file.rs"
        );
        assert!(unit.is_project());
        assert_eq!(
            unit.project_path().as_deref(),
            Some("packages/@scope/caf\u{e9} file.rs")
        );
        assert!(SourceUnitId::parse(unit.as_str()).is_ok_and(|parsed| parsed == unit));
        let package =
            SourceUnitId::parse("rift://source/cargo/demo/~/src/lib.rs").expect("package unit");
        assert_eq!(package.project_path(), None);
        for refused in ["", "/src/lib.rs", "src/../lib.rs", "src//lib.rs"] {
            let spelled = SourceUnitId::project(refused);
            assert!(
                SourceUnitId::parse(spelled.as_str()).is_err(),
                "{refused:?}"
            );
        }
        assert!(serde_json::from_value::<SourceUnitId>(json!("rift://file/src/lib.rs")).is_err());
    }

    #[test]
    fn unavailable_read_objects_pair_source_fields_in_serde_and_schema() {
        let schema = serde_json::to_value(schema_for!(ReadWarning)).expect("warning schema");
        let validator = jsonschema::validator_for(&schema).expect("warning schema compiles");
        for (fields, accepted) in [
            (json!({}), true),
            (json!({"unit":null,"range":null}), true),
            (
                json!({"unit":"rift://source/project/lib.rs","range":{"start":1,"end":8}}),
                true,
            ),
            (json!({"unit":"rift://source/project/lib.rs"}), false),
            (json!({"range":{"start":1,"end":8}}), false),
            (json!({"unit":null}), false),
            (json!({"range":null}), false),
            (json!({"unit":null,"range":{"start":1,"end":8}}), false),
            (
                json!({"unit":"rift://source/project/lib.rs","range":null}),
                false,
            ),
        ] {
            let mut wire = json!({
                "code":"object_unavailable", "qualified_name":"S".repeat(4097),
                "field":"name", "bound":4096,
            });
            wire.as_object_mut()
                .expect("warning object")
                .extend(fields.as_object().expect("source fields").clone());
            assert_eq!(validator.is_valid(&wire), accepted, "schema: {wire}");
            let parsed = serde_json::from_value::<ReadWarning>(wire.clone());
            assert_eq!(parsed.is_ok(), accepted, "serde: {wire}");
            if let Ok(warning) = parsed {
                let encoded = serde_json::to_value(&warning).expect("warning serializes");
                assert_eq!(encoded["code"], "object_unavailable");
                assert_eq!(encoded["qualified_name"], "S".repeat(4097));
                assert!(validator.is_valid(&encoded));
                assert_eq!(
                    serde_json::from_value::<ReadWarning>(encoded).expect("warning roundtrip"),
                    warning
                );
            }
        }
    }

    #[test]
    fn unavailable_read_objects_refuse_invalid_fields_and_source_ranges() {
        for fields in [
            json!({"field":""}),
            json!({"field":"x".repeat(129)}),
            json!({"bound":0}),
            json!({"unit":"rift://source/project/lib.rs","range":{"start":8,"end":1}}),
            json!({"unit":"rift://source/project/../lib.rs","range":{"start":1,"end":8}}),
            json!({"unexpected":true}),
        ] {
            let mut wire = json!({"code":"object_unavailable", "qualified_name":"start",
                "field":"name", "bound":4096});
            wire.as_object_mut()
                .expect("warning object")
                .extend(fields.as_object().expect("source fields").clone());
            assert!(
                serde_json::from_value::<ReadWarning>(wire.clone()).is_err(),
                "{wire}"
            );
        }
    }

    #[test]
    fn search_scope_uses_the_shared_named_codec_and_preserves_legacy_spelling() {
        let schema = serde_json::to_value(schema_for!(SearchScope)).expect("scope schema");
        let validator = jsonschema::validator_for(&schema).expect("scope schema compiles");
        for (wire, scope) in [
            ("local", SearchScope::Local),
            ("global", SearchScope::Global),
            ("all", SearchScope::All),
            (
                "local@cloud",
                SearchScope::NamedLocal {
                    name: "cloud".to_owned(),
                },
            ),
            (
                "local:cloud",
                SearchScope::ProfileLocal {
                    name: "cloud".to_owned(),
                },
            ),
            (
                "local@cloud:docs",
                SearchScope::NamedProfileLocal {
                    project: "cloud".to_owned(),
                    name: "docs".to_owned(),
                },
            ),
        ] {
            assert!(validator.is_valid(&json!(wire)));
            assert_eq!(
                serde_json::from_value::<SearchScope>(json!(wire)).expect("accepted scope"),
                scope
            );
            assert_eq!(
                serde_json::to_value(scope).expect("scope serializes"),
                json!(wire)
            );
        }
        for wire in [
            "local@",
            "local@local",
            "local@global",
            "local@all",
            "local@Cloud",
            "local@cloud/path",
            "local@cloud%2D",
            "local:",
            "local:local",
            "local:global",
            "local:all",
            "local:Cloud",
            "local:cloud/path",
            "local:cloud%2D",
            "local#cloud",
            "local%23cloud",
            "local@cloud:",
            "local@cloud:all",
            "local@all:docs",
            "local@cloud:Docs",
            "local@cloud#docs",
            "local:docs@cloud",
            "local@cloud:docs:api",
            "npm/npmjs.org/beacon@1.0.0",
        ] {
            assert!(!validator.is_valid(&json!(wire)));
            assert!(serde_json::from_value::<SearchScope>(json!(wire)).is_err());
        }
        for name in [
            String::new(),
            "global".to_owned(),
            "Cloud".to_owned(),
            "x".repeat(crate::identity::SYMBOL_FQDN_BYTES_MAX + 1),
        ] {
            assert!(serde_json::to_value(SearchScope::NamedLocal { name: name.clone() }).is_err());
            assert!(
                serde_json::to_value(SearchScope::NamedProfileLocal {
                    project: "cloud".to_owned(),
                    name: name.clone(),
                })
                .is_err()
            );
            assert!(
                serde_json::to_value(SearchScope::NamedProfileLocal {
                    project: name.clone(),
                    name: "docs".to_owned(),
                })
                .is_err()
            );
            assert!(serde_json::to_value(SearchScope::ProfileLocal { name }).is_err());
        }
    }

    #[test]
    fn search_scope_named_bound_matches_the_shared_codec_and_schema() {
        let name = "x".repeat(crate::identity::SYMBOL_FQDN_BYTES_MAX - "local@".len());
        let scope = SearchScope::NamedLocal { name };
        let wire = serde_json::to_value(&scope).expect("exact bound serializes");
        assert_eq!(
            serde_json::from_value::<SearchScope>(wire.clone()).expect("exact bound parses"),
            scope
        );
        let past_bound = format!("{}x", wire.as_str().expect("scope is a string"));
        assert!(serde_json::from_value::<SearchScope>(json!(past_bound)).is_err());
        let schema = serde_json::to_value(schema_for!(SearchScope)).expect("schema serializes");
        assert_eq!(
            schema["maxLength"],
            json!(crate::identity::SYMBOL_FQDN_BYTES_MAX)
        );
        assert_eq!(
            schema["anyOf"][1]["pattern"],
            json!(crate::identity::LOCAL_SCOPE_PATTERN)
        );
    }

    #[test]
    fn reserved_scope_words_agree_between_codec_and_schema_in_every_position() {
        let schema = serde_json::to_value(schema_for!(SearchScope)).expect("scope schema");
        let validator = jsonschema::validator_for(&schema).expect("scope schema compiles");
        let positions: [fn(&str) -> String; 4] = [
            |word| format!("local@{word}"),
            |word| format!("local:{word}"),
            |word| format!("local@{word}:docs"),
            |word| format!("local@cloud:{word}"),
        ];
        for (word, reserved) in [
            ("local", true),
            ("global", true),
            ("all", true),
            ("locals", false),
            ("global-api", false),
            ("all_docs", false),
            ("allx", false),
        ] {
            assert_eq!(
                crate::identity::valid_registration_name(word),
                !reserved,
                "{word}"
            );
            for position in positions {
                let scope = position(word);
                let codec = serde_json::from_value::<SearchScope>(json!(scope)).is_ok();
                assert_eq!(codec, !reserved, "codec: {scope}");
                assert_eq!(
                    validator.is_valid(&json!(scope)),
                    !reserved,
                    "schema: {scope}"
                );
            }
        }
    }

    #[test]
    fn search_extra_profile_scope_bound_matches_the_shared_codec_and_schema() {
        let name = "x".repeat(crate::identity::SYMBOL_FQDN_BYTES_MAX - "local@sample:".len());
        let scope = SearchScope::NamedProfileLocal {
            project: "sample".to_owned(),
            name: name.clone(),
        };
        let wire = serde_json::to_value(&scope).expect("exact extra profile bound serializes");
        assert_eq!(
            serde_json::from_value::<SearchScope>(wire.clone())
                .expect("exact extra profile bound parses"),
            scope
        );
        let schema = serde_json::to_value(schema_for!(SearchScope)).expect("scope schema");
        let validator = jsonschema::validator_for(&schema).expect("scope schema compiles");
        assert!(validator.is_valid(&wire));
        let overbound = json!(format!("local@sample:{name}x"));
        assert!(!validator.is_valid(&overbound));
        assert!(serde_json::from_value::<SearchScope>(overbound).is_err());
        assert_eq!(
            scope.project_namespace(),
            Some(crate::identity::SymbolNamespace::NamedProfileLocal {
                project: "sample".to_owned(),
                name,
            })
        );
        assert!(scope.is_project());
        assert!(!SearchScope::All.is_project());
        assert_eq!(SearchScope::Global.project_namespace(), None);
    }

    #[test]
    fn search_profile_scope_bound_and_default_preserve_primary_project() {
        assert_eq!(SearchScope::default(), SearchScope::Local);
        assert_ne!(
            serde_json::from_value::<SearchScope>(json!("local:docs")).expect("profile scope"),
            serde_json::from_value::<SearchScope>(json!("local@docs")).expect("extra scope"),
        );
        let name = "x".repeat(crate::identity::SYMBOL_FQDN_BYTES_MAX - "local:".len());
        let scope = SearchScope::ProfileLocal { name: name.clone() };
        let wire = serde_json::to_value(&scope).expect("exact profile bound serializes");
        assert_eq!(
            serde_json::from_value::<SearchScope>(wire.clone())
                .expect("exact profile bound parses"),
            scope
        );
        let schema = serde_json::to_value(schema_for!(SearchScope)).expect("scope schema");
        let validator = jsonschema::validator_for(&schema).expect("scope schema compiles");
        assert!(validator.is_valid(&wire));
        let overbound = json!(format!("local:{name}x"));
        assert!(!validator.is_valid(&overbound));
        assert!(serde_json::from_value::<SearchScope>(overbound).is_err());
        assert!(
            serde_json::to_value(SearchScope::ProfileLocal {
                name: format!("{name}x")
            })
            .is_err()
        );
    }

    /// Each edge kind label matches the spelling serde emits.
    #[test]
    fn edge_kind_labels_match_serde() {
        for kind in EdgeKind::VARIANTS {
            assert_eq!(
                serde_json::to_value(kind).expect("serializes"),
                json!(kind.as_ref())
            );
        }
    }

    /// The kinds the advertised schema pattern accepts are the kinds `ExactKind` accepts,
    /// over both sides of every rule the pattern states.
    #[test]
    fn exact_kind_schema_pattern_equals_the_kind_rule() {
        let schema = serde_json::to_value(schema_for!(super::ExactKind)).expect("kind schema");
        let validator = jsonschema::validator_for(&schema).expect("the kind schema compiles");
        let samples = [
            ("function", true),
            ("type_alias", true),
            ("rust.struct", true),
            ("enum-member", true),
            ("F9", true),
            ("", false),
            ("9struct", false),
            ("_private", false),
            (".hidden", false),
            ("two words", false),
            ("kind:dialect", false),
            ("naïve", false),
        ];
        for (kind, accepted) in samples {
            assert_eq!(
                validator.is_valid(&json!(kind)),
                accepted,
                "schema: {kind:?}"
            );
            let parsed = super::ExactKind::try_from(kind.to_owned());
            assert_eq!(parsed.is_ok(), accepted, "rule: {kind:?}");
            assert_eq!(
                super::ExactKind(kind.to_owned()).is_valid(),
                accepted,
                "held: {kind:?}"
            );
            if let Err(error) = parsed {
                assert_eq!(error.kind(), kind);
                assert!(error.to_string().contains("such as `function`"), "{error}");
            }
        }
    }

    /// A refused identity segment renders with the segment it read and the two
    /// forms it accepts, so an operator fixing `rift.toml` sees both.
    #[test]
    fn a_refused_language_identity_names_the_segment_and_the_accepted_forms() {
        let error =
            Language::from_identity_segment("Rust").expect_err("an uppercase word is refused");
        assert_eq!(error.segment(), "Rust");
        let rendered = error.to_string();
        assert!(rendered.contains("\"Rust\""), "{rendered}");
        assert!(rendered.contains("name:dialect"), "{rendered}");
        assert!(
            std::error::Error::source(&error).is_none(),
            "the refusal carries no source"
        );
    }

    /// Attribute arguments and `#[serde(default = ...)]` functions are both compiled apart
    /// from the schema; this pins the advertised default to the constant the field's
    /// default function returns.
    #[test]
    fn symbol_lookup_params_schema_page_default_equals_the_enforced_constant() {
        let schema = serde_json::to_value(schema_for!(SymbolLookupParams)).expect("schema");
        assert_eq!(schema["properties"]["page"]["default"], json!(PAGE_DEFAULT));
    }

    /// A `global_page_warning` carries the global API's `detail` as it arrived, so its
    /// advertised `maxLength` is the bound the client accepts a detail under.
    #[test]
    fn global_page_warning_schema_detail_length_equals_the_global_bound() {
        let schema = serde_json::to_value(schema_for!(ReadWarning)).expect("warning schema");
        let arm = schema["oneOf"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|arm| arm["properties"]["code"]["const"] == "global_page_warning")
            .expect("the warning union holds a global_page_warning arm");
        assert_eq!(
            arm["properties"]["detail"]["maxLength"],
            json!(GLOBAL_WARNING_DETAIL_CHARS_MAX)
        );
    }

    /// The schema's `maximum` on `max_results` and `accepted_limit`'s refusal both read
    /// `PAGE_LIMIT_MAX`; this pins the advertised maximum to that one constant.
    #[test]
    fn symbol_lookup_params_schema_limit_maximum_equals_the_enforced_constant() {
        let schema = serde_json::to_value(schema_for!(SymbolLookupParams)).expect("schema");
        assert_eq!(
            schema["properties"]["max_results"]["maximum"],
            json!(PAGE_LIMIT_MAX)
        );
    }

    /// An omitted `include` attaches no projection: the schema advertises no default object,
    /// and the decoded request carries none.
    #[test]
    fn symbol_lookup_params_include_omitted_attaches_nothing() {
        let schema = serde_json::to_value(schema_for!(SymbolLookupParams)).expect("schema");
        assert_eq!(schema["properties"]["include"].get("default"), None);
        let params = serde_json::from_value::<SymbolLookupParams>(json!({"name": "Beacon"}))
            .expect("a request naming only `name` decodes");
        assert!(params.include.is_empty(), "{:?}", params.include);
    }

    /// `scope` takes serde's `default`, which reads the enum's own `Default`; this pins
    /// the advertised default to the `project` member that impl selects.
    #[test]
    fn symbol_lookup_params_schema_scope_default_is_local() {
        let schema = serde_json::to_value(schema_for!(SymbolLookupParams)).expect("schema");
        assert_eq!(schema["properties"]["scope"]["default"], json!("local"));
        assert_eq!(
            serde_json::to_value(SearchScope::default()).expect("serialize"),
            json!("local")
        );
    }

    /// `include: {"source": true}` names no `SymbolInclude` member: a declaration's source
    /// is read by `facets`. A request naming it is refused at deserialization, and the refusal
    /// names the accepted members.
    #[test]
    fn symbol_lookup_include_refuses_source_and_names_the_accepted_values() {
        let error = serde_json::from_value::<SymbolLookupParams>(
            json!({"name": "Beacon", "include": {"source": true}}),
        )
        .expect_err("`source` is no include member");
        let message = error.to_string();
        assert!(
            message.contains("unknown field `source`")
                && message.contains("history")
                && message.contains("documentation"),
            "{message}"
        );
    }

    #[test]
    fn revision_id_schema_states_the_enforced_length_bound() {
        let schema = serde_json::to_value(schema_for!(RevisionId)).expect("revision id schema");
        assert_eq!(schema["maxLength"], json!(REVISION_ID_BYTES_MAX));
        assert_eq!(schema["minLength"], json!(1));
    }

    #[test]
    fn revision_id_violation_classifies_what_the_schema_pattern_rejects() {
        let cases = [
            ("", Some(RevisionIdViolation::Empty)),
            (
                "a".repeat(REVISION_ID_BYTES_MAX + 1).leak() as &str,
                Some(RevisionIdViolation::TooLong),
            ),
            (
                "rev with space",
                Some(RevisionIdViolation::CharsetForbidden),
            ),
            ("HEAD@{1}", Some(RevisionIdViolation::CharsetForbidden)),
            ("~1", Some(RevisionIdViolation::AncestryInvalid)),
            ("^", Some(RevisionIdViolation::AncestryInvalid)),
            ("HEAD~1/src", Some(RevisionIdViolation::AncestryInvalid)),
            ("HEAD~x", Some(RevisionIdViolation::AncestryInvalid)),
            ("HEAD~1", None),
            ("HEAD~", None),
            ("HEAD^", None),
            ("main^2~3", None),
            ("main", None),
            ("feature/rev-reads", None),
            ("v0.0.6", None),
            ("dd0a482", None),
        ];
        let schema = serde_json::to_value(schema_for!(RevisionId)).expect("revision schema");
        let advertised = jsonschema::validator_for(&schema).expect("the schema compiles");
        for (spelling, expected) in cases {
            assert_eq!(
                RevisionId(spelling.to_owned()).violation(),
                expected,
                "spelling {spelling:?}"
            );
            assert_eq!(
                advertised.is_valid(&json!(spelling)),
                expected.is_none(),
                "the advertised schema and the classifier agree on {spelling:?}"
            );
        }
    }

    #[test]
    fn revision_id_violations_spell_their_serialized_labels() {
        for (violation, label) in [
            (RevisionIdViolation::Empty, "empty"),
            (RevisionIdViolation::TooLong, "too_long"),
            (RevisionIdViolation::CharsetForbidden, "charset_forbidden"),
            (RevisionIdViolation::AncestryInvalid, "ancestry_invalid"),
        ] {
            assert_eq!(violation.as_str(), label);
            assert_eq!(
                serde_json::to_value(violation).expect("serialize"),
                json!(label)
            );
        }
    }

    #[test]
    fn identity_segment_is_the_name_when_no_dialect_is_set() {
        let language = Language {
            name: "rust".to_owned(),
            dialect: None,
        };
        assert_eq!(language.identity_segment(), "rust");
    }

    #[test]
    fn identity_segment_joins_name_and_dialect_with_a_colon() {
        let language = Language {
            name: "typescript".to_owned(),
            dialect: Some("tsx".to_owned()),
        };
        assert_eq!(language.identity_segment(), "typescript:tsx");
    }

    #[test]
    fn language_identity_segment_parser_is_exact_inverse() {
        for segment in ["rust", "typescript:tsx", "objective-c"] {
            let language = Language::from_identity_segment(segment).expect("valid identity");
            assert_eq!(language.identity_segment(), segment);
        }
        for segment in ["", "Rust", "rust:", ":rs", "rust:macro:item", "rust lang"] {
            let error = Language::from_identity_segment(segment).expect_err("invalid identity");
            assert_eq!(error.segment(), segment);
        }
        let oversized = format!("a{}", "b".repeat(64));
        assert!(Language::from_identity_segment(&oversized).is_err());
    }

    /// `Language` serializes as the same string [`Language::identity_segment`] renders,
    /// on both a bare name and a `name:dialect` pair, and rejects the object shape the
    /// type used to carry.
    #[test]
    fn language_round_trips_through_its_identity_segment_string() {
        let rust = Language {
            name: "rust".to_owned(),
            dialect: None,
        };
        assert_eq!(
            serde_json::to_value(&rust).expect("serialize"),
            json!("rust")
        );
        assert_eq!(
            serde_json::from_value::<Language>(json!("rust")).expect("deserialize"),
            rust
        );
        let dialect = Language {
            name: "typescript".to_owned(),
            dialect: Some("tsx".to_owned()),
        };
        assert_eq!(
            serde_json::to_value(&dialect).expect("serialize"),
            json!("typescript:tsx")
        );
        assert_eq!(
            serde_json::from_value::<Language>(json!("typescript:tsx")).expect("deserialize"),
            dialect
        );
        assert!(serde_json::from_value::<Language>(json!({"name": "rust"})).is_err());
    }

    /// The advertised schema pattern and length are the exact grammar
    /// [`Language::from_identity_segment`] enforces.
    #[test]
    fn language_schema_pattern_equals_the_identity_segment_grammar() {
        let schema = serde_json::to_value(schema_for!(Language)).expect("language schema");
        assert_eq!(schema["type"], json!("string"));
        assert_eq!(schema["pattern"], json!(LANGUAGE_IDENTITY_PATTERN));
        assert_eq!(
            schema["maxLength"],
            json!(super::LANGUAGE_IDENTITY_BYTES_MAX)
        );
        assert!(!super::is_language_word(
            &"a".repeat(super::LANGUAGE_WORD_BYTES_MAX + 1)
        ));
        assert!(super::is_language_word(
            &"a".repeat(super::LANGUAGE_WORD_BYTES_MAX)
        ));
    }

    #[test]
    fn digest_schema_pattern_is_eight_lowercase_hex_characters() {
        let schema = serde_json::to_value(schema_for!(Digest)).expect("digest schema");
        assert_eq!(schema["pattern"], json!(r"^[0-9a-f]{8}$"));
    }

    #[test]
    fn digest_round_trips_an_eight_character_wire_value() {
        let digest = Digest("0123abcd".to_owned());
        let value = serde_json::to_value(&digest).expect("serialize");
        assert_eq!(value, json!("0123abcd"));
        let parsed: Digest = serde_json::from_value(value).expect("deserialize");
        assert_eq!(parsed, digest);
    }

    #[test]
    fn unestablished_symbol_round_trips_with_a_dependency_origin() {
        let value = json!({
            "language": "rust",
            "name": "Beacon",
            "kind": "struct",
            "kinds": ["type"],
            "origin": {
                "location": "dependency",
                "package": { "manager": "cargo", "registry": "crates.io", "name": "beacon-core", "version": "0.1.0" },
                "source_kind": "authored"
            }
        });
        let symbol: Symbol =
            serde_json::from_value(value.clone()).expect("unestablished Symbol decodes");
        assert_eq!(
            symbol.fqdn, None,
            "no accepted evidence established an identity"
        );
        assert_eq!(symbol.modifiers, Vec::<String>::new());
        assert!(!symbol.document_local);
        assert_eq!(
            serde_json::to_value(symbol).expect("unestablished Symbol encodes"),
            value,
            "every empty collection, document_local's false, and a non-default origin stay stable"
        );
    }

    /// `Symbol.origin` omits itself from the wire in the common case: a project
    /// declaration, authored, with no package. Any other case - a dependency, a
    /// package, a differing `source_kind` - keeps `origin` on the wire.
    #[test]
    fn symbol_origin_omits_itself_only_for_the_common_project_authored_case() {
        let common = json!({
            "language": "rust",
            "name": "Beacon",
            "kind": "struct",
            "kinds": ["type"]
        });
        let symbol: Symbol =
            serde_json::from_value(common.clone()).expect("Symbol without origin decodes");
        assert_eq!(
            serde_json::to_value(&symbol).expect("serialize"),
            common,
            "an absent origin round-trips to the common default and stays absent"
        );
        assert_eq!(symbol.origin.source_kind, super::SourceKind::Authored);
        assert_eq!(
            symbol.origin.location,
            Some(super::SourceLocationKind::Project)
        );
    }

    /// The `ProjectPath` pattern states the rules `rift_core::ProjectPath` enforces with no
    /// lookahead, which neither the JSON Schema dialect nor the `regex` crate the global
    /// API client generator reads it with share: the root, no leading, trailing, or doubled
    /// separator, no `.` or `..` segment, no backslash or control character, and no `.rift`
    /// first segment.
    #[test]
    fn project_path_pattern_refuses_what_the_path_rules_refuse() {
        let schema =
            serde_json::to_value(schema_for!(super::ProjectPath)).expect("project path schema");
        let pattern = schema["pattern"].as_str().expect("an advertised pattern");
        assert!(!pattern.contains("(?!"), "no lookahead: {pattern}");
        let validator = jsonschema::validator_for(&json!({ "type": "string", "pattern": pattern }))
            .expect("the advertised pattern compiles");
        let accepted = [
            "",
            "src/lib.rs",
            ".github/workflows/ci.yml",
            ".r",
            ".ri",
            ".rif",
            ".rifts",
            ".rift.toml",
            "src/.rift",
            "...",
            "..a/b",
            "a./.b",
        ];
        for path in accepted {
            assert!(
                validator.is_valid(&json!(path)),
                "{pattern} must accept {path:?}"
            );
        }
        let refused = [
            ".rift",
            ".rift/index",
            "/src",
            "src/",
            "src//lib.rs",
            ".",
            "..",
            "./src",
            "src/./lib.rs",
            "src/..",
            "src\\lib.rs",
            "src/\u{1}.rs",
            "src/\u{7f}.rs",
        ];
        for path in refused {
            assert!(
                !validator.is_valid(&json!(path)),
                "{pattern} must refuse {path:?}"
            );
        }
    }

    #[test]
    fn source_unit_id_schema_pattern_is_resolver_then_project_path_charset() {
        let schema = serde_json::to_value(schema_for!(SourceUnitId)).expect("source unit schema");
        assert_eq!(
            schema["pattern"],
            json!(
                r"^rift://source/[a-z][a-z0-9_.-]{0,127}/(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|%[0-9A-F]{2})+(?:/(?:[A-Za-z0-9._!$&'()*+,;=:@~-]|%[0-9A-F]{2})+)*$"
            )
        );
    }

    /// Every served identity accepts an `@` inside its path. `rift_core::encode_path`
    /// keeps `@` literal because RFC
    /// 3986 lists it in the path set, so a pattern that left it out refused an identity the
    /// server had itself minted: every npm scoped package directory reached it.
    #[test]
    fn every_identity_pattern_accepts_the_path_bytes_the_encoder_keeps() {
        let cases = [
            (
                serde_json::to_value(schema_for!(SourceUnitId)).expect("source unit schema"),
                "rift://source/project/packages/@scope/name/package.json",
            ),
            (
                serde_json::to_value(schema_for!(SymbolFqdn)).expect("symbol schema"),
                "rift://symbol/local/~/json/packages/@scope/name/name",
            ),
        ];
        for (schema, identity) in cases {
            let pattern = schema["pattern"].as_str().expect("an advertised pattern");
            let validator = jsonschema::validator_for(&schema)
                .expect("the advertised identity schema compiles");
            assert!(
                validator.is_valid(&json!(identity)),
                "{pattern} must accept {identity}"
            );
        }
    }

    /// The tier warnings carry the evidence a caller weighs, so each one is pinned to the
    /// `code` its consumers match on and to the members that carry that evidence.
    #[test]
    fn every_tier_warning_round_trips_under_its_code_tag() {
        let cases = [
            (
                ReadWarning::VectorIndexPreparing {
                    prepared: 1_200,
                    total: 4_800,
                    ready_in: Duration::from_millis(45_000),
                    detail: "Vector search is being prepared".to_owned(),
                },
                json!({
                    "code": "vector_index_preparing",
                    "prepared": 1_200,
                    "total": 4_800,
                    "ready_in": "45s",
                    "detail": "Vector search is being prepared",
                }),
            ),
            (
                ReadWarning::HistoryStoreFilling {
                    analyzed: 40,
                    total: 100,
                    detail: "the history store has analyzed 40 of 100 commits".to_owned(),
                },
                json!({
                    "code": "history_store_filling",
                    "analyzed": 40,
                    "total": 100,
                    "detail": "the history store has analyzed 40 of 100 commits",
                }),
            ),
            (
                ReadWarning::VectorRankingUnavailable {
                    detail: "the model weights could not be acquired".to_owned(),
                },
                json!({
                    "code": "vector_ranking_unavailable",
                    "detail": "the model weights could not be acquired",
                }),
            ),
            (
                ReadWarning::LexicalRankingUnavailable {
                    detail: "the full-text index did not open".to_owned(),
                },
                json!({
                    "code": "lexical_ranking_unavailable",
                    "detail": "the full-text index did not open",
                }),
            ),
            (
                ReadWarning::SourceUnavailable {
                    unit: Some(SourceUnitId(
                        "rift://source/project/src/invalid.rs".to_owned(),
                    )),
                    detail: "src/invalid.rs is not UTF-8 and is absent from the index".to_owned(),
                },
                json!({
                    "code": "source_unavailable",
                    "unit": "rift://source/project/src/invalid.rs",
                    "detail": "src/invalid.rs is not UTF-8 and is absent from the index",
                }),
            ),
            (
                ReadWarning::LockfileExcluded {
                    files: vec![SourceUnitId("rift://source/project/Cargo.lock".to_owned())],
                    detail: "Cargo.lock is left out of search".to_owned(),
                },
                json!({
                    "code": "lockfile_excluded",
                    "files": ["rift://source/project/Cargo.lock"],
                    "detail": "Cargo.lock is left out of search",
                }),
            ),
            (
                ReadWarning::SymbolDisagreement {
                    symbol: SymbolFqdn::parse("rift://symbol/local/~/rust/app/Beacon")
                        .expect("canonical symbol FQDN"),
                    providers: vec!["history".to_owned(), "syntax".to_owned()],
                    detail: "normalization selected one presentation for this symbol; \
                             history, syntax disagree on at least one field"
                        .to_owned(),
                },
                json!({
                    "code": "symbol_disagreement",
                    "symbol": "rift://symbol/local/~/rust/app/Beacon",
                    "providers": ["history", "syntax"],
                    "detail": "normalization selected one presentation for this symbol; \
                               history, syntax disagree on at least one field",
                }),
            ),
        ];
        assert_round_trips(cases);
    }

    /// The package warnings a `global` or `all` answer rides with, pinned the same way.
    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "one table pins every package warning wire shape"
    )]
    fn every_package_warning_round_trips_under_its_code_tag() {
        let cases = [
            (
                ReadWarning::GlobalAccessDisabled,
                json!({ "code": "global_access_disabled" }),
            ),
            (
                ReadWarning::GlobalApiUnavailable {
                    failure_class: GlobalFailureClass::RetryExhausted,
                },
                json!({
                    "code": "global_api_unavailable",
                    "failure_class": "retry_exhausted",
                }),
            ),
            (
                ReadWarning::GlobalPublicationIncompatible {
                    failure_class: GlobalFailureClass::PublicationFormat,
                },
                json!({
                    "code": "global_publication_incompatible",
                    "failure_class": "publication_format",
                }),
            ),
            (
                ReadWarning::GlobalResponseInvalid {
                    failure_class: GlobalFailureClass::ResponseTruncated,
                },
                json!({
                    "code": "global_response_invalid",
                    "failure_class": "response_truncated",
                }),
            ),
            (
                ReadWarning::GlobalPageWarning {
                    warning_code: GlobalPageWarningCode::SourceTruncated,
                    detail: Some("source exceeded the active bound".to_owned()),
                },
                json!({
                    "code": "global_page_warning",
                    "warning_code": "source_truncated",
                    "detail": "source exceeded the active bound",
                }),
            ),
            (
                ReadWarning::PackageAbsent {
                    package: PackageIdentity {
                        manager: "cargo".to_owned(),
                        registry: "crates.io".to_owned(),
                        name: "missing-helper".to_owned(),
                        version: "0.1.0".to_owned(),
                    },
                },
                json!({
                    "code": "package_absent",
                    "package": {
                        "manager": "cargo",
                        "registry": "crates.io",
                        "name": "missing-helper",
                        "version": "0.1.0",
                    },
                }),
            ),
            (
                ReadWarning::PackageRequirementAbsent {
                    entry: PackageContextEntry::new(
                        "cargo",
                        "missing-helper",
                        PackageSelector::Requirement("^0.1".to_owned()),
                        PackageAvailability::Canonical,
                    ),
                },
                json!({
                    "code": "package_requirement_absent",
                    "entry": {
                        "manager": "cargo",
                        "name": "missing-helper",
                        "requirement": "^0.1",
                        "availability": "canonical",
                    },
                }),
            ),
            (
                ReadWarning::PackageSubstituted {
                    entry: PackageContextEntry::new(
                        "npm",
                        "typescript",
                        PackageSelector::Requirement("~5.7.2".to_owned()),
                        PackageAvailability::Canonical,
                    ),
                    package: PackageIdentity {
                        manager: "npm".to_owned(),
                        registry: "registry.npmjs.org".to_owned(),
                        name: "typescript".to_owned(),
                        version: "5.9.3".to_owned(),
                    },
                },
                json!({
                    "code": "package_substituted",
                    "entry": {
                        "manager": "npm",
                        "name": "typescript",
                        "requirement": "~5.7.2",
                        "availability": "canonical",
                    },
                    "package": {
                        "manager": "npm",
                        "registry": "registry.npmjs.org",
                        "name": "typescript",
                        "version": "5.9.3",
                    },
                }),
            ),
            (
                ReadWarning::PackageUnavailable {
                    entry: PackageContextEntry::new(
                        "cargo",
                        "helper",
                        PackageSelector::Requirement("^0.1".to_owned()),
                        PackageAvailability::Git,
                    ),
                    reason: crate::dependencies::GIT_UNAVAILABLE_REASON.to_owned(),
                },
                json!({
                    "code": "package_unavailable",
                    "entry": {
                        "manager": "cargo",
                        "name": "helper",
                        "requirement": "^0.1",
                        "availability": "git",
                    },
                    "reason": crate::dependencies::GIT_UNAVAILABLE_REASON,
                }),
            ),
            (
                ReadWarning::PackageContextDegraded {
                    resolver: "cargo".to_owned(),
                    reason: "cargo is not on PATH; the lockfile alone was read".to_owned(),
                },
                json!({
                    "code": "package_context_degraded",
                    "resolver": "cargo",
                    "reason": "cargo is not on PATH; the lockfile alone was read",
                }),
            ),
        ];
        assert_round_trips(cases);
    }

    /// Each warning serializes to the wire value beside it, and reads back equal.
    fn assert_round_trips<const COUNT: usize>(cases: [(ReadWarning, serde_json::Value); COUNT]) {
        for (warning, wire) in cases {
            assert_eq!(serde_json::to_value(&warning).expect("serialize"), wire);
            let parsed: ReadWarning = serde_json::from_value(wire).expect("deserialize");
            assert_eq!(parsed, warning);
        }
    }

    #[test]
    fn the_query_narrowing_warning_round_trips_under_its_code_tag() {
        let warning = ReadWarning::QueryNarrowed { terms_max: 32 };
        let wire = json!({ "code": "query_narrowed", "terms_max": 32 });
        assert_eq!(serde_json::to_value(&warning).expect("serialize"), wire);
        let parsed: ReadWarning = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(parsed, warning);
    }

    #[test]
    fn the_lexical_truncation_warning_round_trips_under_its_code_tag() {
        let warning = ReadWarning::LexicalRankingTruncated { matches_max: 1_000 };
        let wire = json!({ "code": "lexical_ranking_truncated", "matches_max": 1_000 });
        assert_eq!(serde_json::to_value(&warning).expect("serialize"), wire);
        let parsed: ReadWarning = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(parsed, warning);
    }

    /// An empty kind list is omitted, so absence is the signal a caller reads.
    #[test]
    fn the_edge_coverage_warning_omits_an_empty_kind_list() {
        let cases = [
            (
                ReadWarning::EdgeCoverageMissing {
                    kinds: vec![EdgeKind::Implements],
                    detail: "no lane populates the requested kind implements".to_owned(),
                },
                json!({
                    "code": "edge_coverage_missing",
                    "kinds": ["implements"],
                    "detail": "no lane populates the requested kind implements",
                }),
            ),
            (
                ReadWarning::EdgeCoverageMissing {
                    kinds: Vec::new(),
                    detail: "no lane populates the requested coverage".to_owned(),
                },
                json!({
                    "code": "edge_coverage_missing",
                    "detail": "no lane populates the requested coverage",
                }),
            ),
        ];
        for (warning, wire) in cases {
            assert_eq!(serde_json::to_value(&warning).expect("serialize"), wire);
            let parsed: ReadWarning = serde_json::from_value(wire).expect("deserialize");
            assert_eq!(parsed, warning);
        }
    }

    #[test]
    fn the_pattern_matches_truncation_warning_round_trips_and_bounds_its_files() {
        let warning = ReadWarning::PatternMatchesTruncated {
            matches_per_file: 1_000,
            files: vec![SourceUnitId("rift://source/project/src/many.rs".to_owned())],
        };
        let wire = json!({
            "code": "pattern_matches_truncated",
            "matches_per_file": 1_000,
            "files": ["rift://source/project/src/many.rs"],
        });
        assert_eq!(serde_json::to_value(&warning).expect("serialize"), wire);
        let parsed: ReadWarning = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(parsed, warning);
        let schema = serde_json::to_value(schema_for!(ReadWarning)).expect("warning schema");
        let arm = schema["oneOf"]
            .as_array()
            .and_then(|arms| {
                arms.iter().find(|arm| {
                    arm["properties"]["code"]["const"] == json!("pattern_matches_truncated")
                })
            })
            .expect("the schema advertises the match-bound warning");
        assert_eq!(
            arm["properties"]["files"]["maxItems"],
            json!(SOURCE_WARNINGS_MAX),
            "the advertised bound is the one the server cuts at"
        );
    }

    #[test]
    fn the_pattern_index_preparation_warning_round_trips_under_its_code_tag() {
        let warning = ReadWarning::PatternIndexPreparing {
            prepared: 12_000,
            total: 17_500,
            detail: "12000 of 17500 rows of file text are in the trigram index".to_owned(),
        };
        let wire = json!({
            "code": "pattern_index_preparing",
            "prepared": 12_000,
            "total": 17_500,
            "detail": "12000 of 17500 rows of file text are in the trigram index",
        });
        assert_eq!(serde_json::to_value(&warning).expect("serialize"), wire);
        let parsed: ReadWarning = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(parsed, warning);
    }

    #[test]
    fn the_local_index_preparation_warning_omits_unknown_progress() {
        let warning = ReadWarning::LocalIndexPreparing {
            prepared: 0,
            total: None,
            ready_in: None,
            detail: "selected local files are still being prepared".to_owned(),
        };
        let wire = json!({
            "code": "local_index_preparing",
            "prepared": 0,
            "detail": "selected local files are still being prepared",
        });
        assert_eq!(serde_json::to_value(&warning).expect("serialize"), wire);
        let parsed: ReadWarning = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(parsed, warning);
    }

    #[test]
    fn the_large_file_warnings_round_trip_under_their_code_tags() {
        let cases = [
            (
                ReadWarning::LargeFileSkipped {
                    skipped: 2,
                    detail: "2 selected files are past max_chunk".to_owned(),
                },
                json!({
                    "code": "large_file_skipped",
                    "skipped": 2,
                    "detail": "2 selected files are past max_chunk",
                }),
            ),
            (
                ReadWarning::LargeFileUnparsed {
                    files: vec![SourceUnitId("rift://source/project/big.js".to_owned())],
                    detail: "big.js is past max_file".to_owned(),
                },
                json!({
                    "code": "large_file_unparsed",
                    "files": ["rift://source/project/big.js"],
                    "detail": "big.js is past max_file",
                }),
            ),
        ];
        assert_round_trips(cases);
    }

    #[test]
    fn the_results_truncation_warning_round_trips_under_its_code_tag() {
        let warning = ReadWarning::ResultsTruncated { results_max: 1_000 };
        let wire = json!({ "code": "results_truncated", "results_max": 1_000 });
        assert_eq!(serde_json::to_value(&warning).expect("serialize"), wire);
        let parsed: ReadWarning = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(parsed, warning);
    }

    #[test]
    fn the_read_warning_schema_advertises_every_tier_warning() {
        let schema = serde_json::to_value(schema_for!(ReadWarning)).expect("warning schema");
        let arms = schema["oneOf"].as_array().cloned().unwrap_or_default();
        let codes: Vec<serde_json::Value> = arms
            .iter()
            .map(|arm| arm["properties"]["code"].clone())
            .collect();
        for code in [
            "stale_index",
            "vector_index_preparing",
            "vector_ranking_unavailable",
            "lexical_ranking_unavailable",
            "query_narrowed",
            "lexical_ranking_truncated",
            "results_truncated",
            "pattern_matches_truncated",
            "pattern_index_preparing",
            "source_unavailable",
            "large_file_skipped",
            "large_file_unparsed",
            "symbol_disagreement",
            "global_access_disabled",
            "global_api_unavailable",
            "global_publication_incompatible",
            "global_response_invalid",
            "global_page_warning",
            "package_absent",
            "package_requirement_absent",
            "package_unavailable",
            "package_context_degraded",
            "edge_coverage_missing",
            "history_store_filling",
        ] {
            assert!(
                codes.contains(&json!({ "const": code, "type": "string" })),
                "the schema must advertise {code}: {codes:?}"
            );
        }
        for removed in ["global_index_unavailable", "package_skipped"] {
            assert!(
                !codes.contains(&json!({ "const": removed, "type": "string" })),
                "the global route emits no {removed}: {codes:?}"
            );
        }
    }

    #[test]
    fn global_warning_schema_bounds_failure_class_and_carries_no_counts() {
        let warning_schema = serde_json::to_value(schema_for!(ReadWarning)).expect("schema");
        let arms = warning_schema["oneOf"]
            .as_array()
            .expect("tagged warning schema");
        let arm = arms
            .iter()
            .find(|arm| {
                arm["properties"]["code"]
                    == json!({
                        "const": "global_api_unavailable",
                        "type": "string",
                    })
            })
            .expect("global API warning schema");
        // A set: the member order follows whether a workspace build enables serde_json's
        // `preserve_order`, which the schema never promises.
        let properties: std::collections::BTreeSet<&str> = arm["properties"]
            .as_object()
            .expect("an arm names its properties")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            properties,
            std::collections::BTreeSet::from(["code", "failure_class"])
        );

        let failure_schema =
            serde_json::to_value(schema_for!(GlobalFailureClass)).expect("failure class schema");
        assert_eq!(
            failure_schema["oneOf"]
                .as_array()
                .expect("failure class schema")
                .iter()
                .map(|arm| arm["const"].clone())
                .collect::<Vec<_>>(),
            vec![
                json!("connection"),
                json!("timeout"),
                json!("retry_exhausted"),
                json!("authentication"),
                json!("credential_configuration"),
                json!("non_success_response"),
                json!("invalid_response"),
                json!("response_truncated"),
                json!("publication_format"),
                json!("corpus_revision"),
                json!("required_field_set"),
            ]
        );
    }

    #[test]
    fn ordinary_symbol_fqdn_serde_and_schema_use_the_canonical_codec() {
        let schema = serde_json::to_value(schema_for!(SymbolFqdn)).expect("symbol schema");
        let validator = jsonschema::validator_for(&schema).expect("symbol validator");
        for value in [
            "rift://symbol/local/~/python/app#member",
            "rift://symbol/cargo/example/~/rust/example#member",
            "rift://symbol/stdlib/python/~/python/sys#version",
        ] {
            let parsed: SymbolFqdn = serde_json::from_value(json!(value)).expect("canonical ID");
            assert_eq!(
                serde_json::to_value(parsed).expect("symbol serialization"),
                json!(value)
            );
            assert!(validator.is_valid(&json!(value)), "{value}");
        }
        for value in [
            "rift://symbol/rust/src/lib.rs/member#",
            "rift://symbol/local/~/python/app//member",
            "rift://symbol/local/~/python/app/../member",
        ] {
            assert!(
                serde_json::from_value::<SymbolFqdn>(json!(value)).is_err(),
                "{value}"
            );
            assert!(SymbolFqdn::parse(value).is_err(), "{value}");
            assert!(!validator.is_valid(&json!(value)), "{value}");
        }
        let overbound = format!("rift://symbol/local/~/python/app/{}", "S".repeat(8192));
        assert!(serde_json::from_value::<SymbolFqdn>(json!(overbound)).is_err());
        assert!(SymbolFqdn::parse(&overbound).is_err());
        assert!(!validator.is_valid(&json!(overbound)));
    }

    #[test]
    fn source_unit_id_round_trips_a_project_file_and_a_nested_path() {
        for id in [
            "rift://source/project/lib.rs",
            "rift://source/project/crates/rift-server/src/read.rs",
        ] {
            let parsed: SourceUnitId = serde_json::from_value(json!(id)).expect("deserialize");
            assert_eq!(serde_json::to_value(&parsed).expect("serialize"), json!(id));
        }
    }
}

#[cfg(test)]
mod retained_name_tests {
    use super::symbol_name_is_retained;

    #[test]
    fn retained_names_accept_source_whitespace_without_portable_identity() {
        for whitespace in ['\t', '\n', '\r', '\u{000c}'] {
            let name = format!(".first,{whitespace}.second");
            assert!(symbol_name_is_retained(&name, name.len()));
            assert!(!symbol_name_is_retained(&name, name.len() - 1));
            let encoded = serde_json::to_vec(&name).expect("source spelling encodes");
            assert_eq!(
                serde_json::from_slice::<String>(&encoded).expect("source spelling decodes"),
                name
            );
        }
        for name in ["", "bad\0name", "bad\u{000b}name", "bad\u{007f}name"] {
            assert!(!symbol_name_is_retained(name, usize::MAX));
        }
    }
}

/// Most results returned in one global search or pattern page.
pub const GLOBAL_MAX_RESULTS: u64 = 1000;

/// The selected page of global search or pattern results.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GlobalPageParams {
    /// The 1-based page to read.
    #[serde(default = "default_page")]
    #[schemars(range(min = 1_u64))]
    pub page: u64,
    /// Results per page, at most 1000.
    #[serde(default = "default_max_results")]
    #[schemars(range(min = 1_u64, max = GLOBAL_MAX_RESULTS))]
    pub max_results: u64,
}
