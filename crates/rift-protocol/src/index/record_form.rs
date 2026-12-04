//! The stored form of a package publication: one header, then records grouped by source unit.
//!
//! A [`PackageRecordFile`] holds the same facts as a
//! [`PackagePublication`](super::PackagePublication). Context that every
//! row of a unit shares is written once: the unit's identity when its namespace and path spell it,
//! the declaration origin, the declaration source a complete unit already holds, and the
//! module a unit's symbols extend. `rift_core::package_records` writes and reads this form.

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{PackageAnalysisWarning, PackageArtifact, PackageCoverage, PackageDocumentKind};
use crate::documentation::DocumentationIndex;
use crate::identity::{Registry, SymbolNamespace};
use crate::producer::FactProducer;
use crate::read::{
    Digest, Documentation, EdgeDerivation, EdgeKind, EdgeProvider, ExactKind, Extensions,
    IDENTITY_PATH_CHARACTER, LANGUAGE_IDENTITY_PATTERN, Language, ProjectPath, Signature,
    SourceUnitId, SourceUnitSpan, SymbolFqdn, SymbolKind, SymbolOrigin, TypeBinding,
};
use crate::revision::Revision;

/// One stored package publication: the [`PackageRecordHeader`], then the
/// [`PackageRecordLists`].
///
/// The artifact is RFC 8785 canonical JSON, which orders `header` before `records`, so a
/// reader checks the header's revision and counts before it allocates any record.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageRecordFile {
    /// Publication context and the bounds a reader checks first.
    pub header: PackageRecordHeader,
    /// The publication's records.
    pub records: PackageRecordLists,
}

/// Publication context and the counts a reader checks before decoding records.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageRecordHeader {
    /// [`PACKAGE_PUBLICATION_FORMAT_REVISION`](super::PACKAGE_PUBLICATION_FORMAT_REVISION). A
    /// reader refuses any other value.
    #[schemars(range(
        min = super::PACKAGE_PUBLICATION_FORMAT_REVISION,
        max = super::PACKAGE_PUBLICATION_FORMAT_REVISION
    ))]
    pub format_revision: u32,
    /// The FQDN format the records use.
    pub identity_format: u32,
    /// The digest of the analyzer manifest that produced the publication.
    pub analyzer_revision: Digest,
    /// The package or runtime the publication belongs to.
    pub namespace: SymbolNamespace,
    /// The one release the publication analyzed, a release revision of `namespace`.
    pub revision: Revision,
    /// The digest of the package source, over every unit's path and content in unit order.
    pub source_digest: Digest,
    /// Selected immutable artifact when the caller established its identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<PackageArtifact>,
    /// Independent coverage of each selected language.
    pub coverage: Vec<PackageCoverage>,
    /// Documentation facts over the selected source units.
    pub documentation: DocumentationIndex,
    /// What the analyzer could not do, in the order it met each. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 65_536))]
    pub warnings: Vec<PackageAnalysisWarning>,
    /// The number of logical records of each kind the artifact restores.
    pub counts: PackageRecordCounts,
    /// The bytes of every unit's retained source together.
    pub source_bytes: u64,
}

/// The number of logical records of each kind one artifact restores.
#[derive(Clone, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageRecordCounts {
    /// Source units.
    #[schemars(range(max = 5_000_000))]
    pub units: u64,
    /// Logical objects.
    #[schemars(range(max = 50_000_000))]
    pub objects: u64,
    /// Declarations.
    #[schemars(range(max = 50_000_000))]
    pub declarations: u64,
    /// Edges, with or without a source occurrence.
    #[schemars(range(max = 500_000_000))]
    pub edges: u64,
    /// Occurrences.
    #[schemars(range(max = 500_000_000))]
    pub occurrences: u64,
    /// Search documents.
    #[schemars(range(max = 55_000_000))]
    pub documents: u64,
}

/// The records of one publication.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageRecordLists {
    /// Every source unit with the rows read from it, in the publication's unit order.
    #[schemars(length(max = 5_000_000))]
    pub units: Vec<PackageUnitRecord>,
    /// Every logical object, in publication order.
    #[schemars(length(max = 50_000_000))]
    pub objects: Vec<PackageObjectRecord>,
    /// Edges with no source occurrence.
    #[schemars(length(max = 500_000_000))]
    pub edges: Vec<PackageEdgeRecord<RecordSymbol>>,
}

/// One source unit and the rows read from it.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageUnitRecord {
    /// The unit's identity. Absent when the publication namespace and `path` spell it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<SourceUnitId>,
    /// The file's path relative to the package root.
    pub path: ProjectPath,
    /// The language whose provider parsed it.
    pub language: Language,
    /// The digest of the file's whole bytes, whatever `source` retained.
    pub content_digest: Digest,
    /// The file's source, cut at the analyzer's retained-source bound.
    #[schemars(length(max = 67_108_864))]
    pub source: String,
    /// Whether `source` holds the whole file.
    pub source_complete: bool,
    /// The module whose declaration spans the whole unit. A unit-relative symbol extends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<NamespaceSymbolPath>,
    /// The origin every declaration of the unit shares. Absent when it is the publication's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SymbolOrigin>,
    /// Declarations read from the unit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 50_000_000))]
    pub declarations: Vec<PackageDeclarationRecord>,
    /// Edges whose occurrence lies in the unit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 500_000_000))]
    pub edges: Vec<PackageEdgeRecord<UnitRecordSymbol>>,
    /// Occurrences in the unit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 500_000_000))]
    pub occurrences: Vec<PackageOccurrenceRecord>,
    /// Search documents built from the unit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 55_000_000))]
    pub documents: Vec<PackageDocumentRecord>,
    /// The digest of this record's canonical content, its rows included. A reader refuses a
    /// unit record whose content has another digest.
    pub digest: Digest,
}

/// One logical object. See [`Symbol`](crate::read::Symbol) for each field.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageObjectRecord {
    /// The object's identity. Absent for an unestablished symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<RecordSymbol>,
    /// Defining registry of a package symbol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub registry: Option<Registry>,
    /// The language this symbol belongs to.
    pub language: Language,
    /// The name, as written in the source.
    pub name: String,
    /// What this symbol is in the provider's vocabulary.
    pub kind: ExactKind,
    /// Portable classification. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kinds: Vec<SymbolKind>,
    /// Where the object belongs. Absent when it is the publication's own origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SymbolOrigin>,
    /// The symbol this one belongs to. Absent at the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<RecordSymbol>,
    /// Language keywords qualifying the declaration. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modifiers: Vec<String>,
    /// How widely the symbol is visible, in the language's own terms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    /// The types this symbol carries. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<TypeBinding>,
    /// One entry per callable form. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signatures: Vec<Signature>,
    /// Doc comments attached to the declaration. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub documentation: Vec<Documentation>,
    /// Language-specific facts. Absent when empty.
    #[serde(default, skip_serializing_if = "Extensions::is_empty")]
    pub extensions: Extensions,
    /// Whether language semantics confine this symbol to its document. Absent when `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub document_local: bool,
}

/// One declaration read from its unit. See [`PackageSymbol`](super::PackageSymbol).
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageDeclarationRecord {
    /// The declaration's identity.
    pub symbol: UnitRecordSymbol,
    /// Where the declaration came from. Absent when it is the unit's origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SymbolOrigin>,
    /// The declaration's byte range inside its unit.
    pub range: RecordRange,
    /// The grammar kind of the declaration's item syntax element.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub syntax_element_kind: Option<String>,
    /// The one-based line the declaration starts on.
    pub line: u64,
    /// Entries in the logical object's signature array supplied by this binding.
    pub signature_indices: Vec<u64>,
    /// Entries in the logical object's type array supplied by this binding.
    pub type_indices: Vec<u64>,
    /// Entries in the logical object's documentation array supplied by this binding.
    pub documentation_indices: Vec<u64>,
    /// The declaration's own source. Absent when the complete unit holds it at `range`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 67_108_864))]
    pub source: Option<String>,
    /// Whether the declaration's source is whole.
    pub source_complete: bool,
    /// Whether the declaration is public under its language's own rules.
    pub public: bool,
}

/// One edge. At the top level, `S` is [`RecordSymbol`] and the edge has no occurrence; in a
/// unit block, `S` is [`UnitRecordSymbol`] and `occurrence` lies in that unit. See
/// [`StoredEdge`](super::StoredEdge).
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageEdgeRecord<S> {
    /// The symbol the edge starts at.
    pub from: S,
    /// What the edge is in this provider's vocabulary.
    pub kind: ExactKind,
    /// Portable classification.
    #[schemars(length(min = 1))]
    pub kinds: Vec<EdgeKind>,
    /// The symbol the edge points at.
    pub to: S,
    /// The occurrence's byte range inside the unit that holds the record. Absent at the
    /// top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurrence: Option<RecordRange>,
    /// The exact target facet established by the resolver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_facet: Option<SourceUnitSpan>,
    /// The package or runtime release selected for the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_revision: Option<RecordTargetRevision>,
    /// Which analysis produced this edge.
    pub provider: EdgeProvider,
    /// How this edge was established.
    pub derivation: EdgeDerivation,
    /// How likely a `heuristic` edge is to hold, from 0 to 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 0, max = 1))]
    pub confidence: Option<f64>,
    /// The external producer that emitted the edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<FactProducer>,
    /// Edge facts the model has no field for. Absent when empty.
    #[serde(default, skip_serializing_if = "Extensions::is_empty")]
    pub extensions: Extensions,
}

/// One place the unit's source names a symbol. See
/// [`PackageOccurrence`](super::PackageOccurrence).
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageOccurrenceRecord {
    /// The symbol the source names at `range`.
    pub symbol: UnitRecordSymbol,
    /// The occurrence's byte range inside the unit.
    pub range: RecordRange,
    /// The exact target facet established by the resolver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_facet: Option<SourceUnitSpan>,
    /// The package or runtime release selected for the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_revision: Option<RecordTargetRevision>,
    /// The external producer that found the occurrence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<FactProducer>,
}

/// A stored target release, relative to the publication when it is the same release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordTargetRevision {
    /// The release already stated in the publication header.
    Publication,
    /// Another selected target release.
    Exact(Revision),
}

impl Serialize for RecordTargetRevision {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Publication => serializer.serialize_str("publication"),
            Self::Exact(revision) => revision.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for RecordTargetRevision {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        if value == "publication" {
            return Ok(Self::Publication);
        }
        let revision = Revision::parse(&value).map_err(serde::de::Error::custom)?;
        if revision.release_version().is_none() {
            return Err(serde::de::Error::custom(
                "the target revision must name a release",
            ));
        }
        Ok(Self::Exact(revision))
    }
}

impl JsonSchema for RecordTargetRevision {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "RecordTargetRevision".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        json_schema!({
            "anyOf": [
                {"const": "publication"},
                generator.subschema_for::<Revision>()
            ]
        })
    }
}

/// One search document built from the unit. See [`PackageDocument`](super::PackageDocument).
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageDocumentRecord {
    /// The document's identity. A `symbol` document writes its symbol in a unit-row form
    /// ([`UnitRecordSymbol`]). A `file` document writes it whole, such as a notebook cell's
    /// chunk identity, and leaves it out when it is the unit's own identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    /// What the document ranks.
    pub kind: PackageDocumentKind,
    /// The language whose provider parsed the content.
    pub language: Language,
    /// Logical namespace of the document, across releases.
    pub namespace: SymbolNamespace,
    /// The digest of the content this document was built from.
    pub content_digest: Digest,
    /// The declaration name, or the file name including its extension.
    pub name: String,
    /// The container-qualified name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualified_name: Option<String>,
    /// The words the names split into. Absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 65_536))]
    pub identifier_terms: Vec<String>,
    /// The rendered signature, when the declaration has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// The attached documentation body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<String>,
    /// The declaration's own source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 67_108_864))]
    pub declaration_source: Option<String>,
    /// The content the document ranks. Absent when `file_content_from_unit` is set or the
    /// document carries none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 67_108_864))]
    pub file_content: Option<String>,
    /// Set on a `file` document whose content is the unit's whole `source`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_content_from_unit: Option<UnitSourceContent>,
}

/// Marks a file document whose content is its unit's `source`. Written as `true`; a reader
/// refuses `false`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UnitSourceContent;

impl Serialize for UnitSourceContent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(true)
    }
}

impl<'de> Deserialize<'de> for UnitSourceContent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if bool::deserialize(deserializer)? {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom(
                "file_content_from_unit is written only as true",
            ))
        }
    }
}

impl JsonSchema for UnitSourceContent {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "UnitSourceContent".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"const": true})
    }
}

/// A byte range inside the unit that holds the record, written as `[start, length]`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct RecordRange(pub u64, pub u64);

/// A symbol FQDN outside any unit, relative to the publication namespace or written in full.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecordSymbol {
    /// The part of the FQDN after the namespace's prefix, as `python/demo#leaf`.
    Namespace(NamespaceSymbolPath),
    /// The full FQDN of a symbol of another namespace.
    Full(SymbolFqdn),
}

/// A symbol FQDN inside a unit block, relative to the unit's `base` or publication namespace,
/// or written in full.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UnitRecordSymbol {
    /// The part of the FQDN after the unit's `base`: `.` for the base itself, `./path` for a deeper
    /// path, `.#fragment` for a declaration inside it.
    Unit(UnitSymbolSuffix),
    /// The part of the FQDN after the namespace's `rift://symbol/<namespace>/~/` prefix.
    Namespace(NamespaceSymbolPath),
    /// The full FQDN of a symbol of another namespace.
    Full(SymbolFqdn),
}

/// The part of an FQDN after the namespace's `rift://symbol/<namespace>/~/` prefix. It starts at the
/// language segment, as `python/demo#leaf`, so it never starts with `.` or a scheme.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct NamespaceSymbolPath(String);

/// What follows a unit's `base` in a unit-relative identity: nothing, `/path`, `#fragment`,
/// or `/path#fragment`.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct UnitSymbolSuffix(String);

const UNIT_SYMBOL_MARK: char = '.';
const SYMBOL_SCHEME: &str = "rift://";

impl NamespaceSymbolPath {
    /// Accepts a path that starts at a language segment followed by `/`.
    ///
    /// # Errors
    /// Returns a description of the violation.
    pub fn new(path: String) -> Result<Self, &'static str> {
        let (language, rest) = path
            .split_once('/')
            .ok_or("a namespace-relative symbol names its language, then a path")?;
        if rest.is_empty() || Language::from_identity_segment(language).is_err() {
            return Err("a namespace-relative symbol starts at its language segment");
        }
        Ok(Self(path))
    }

    /// The path as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl UnitSymbolSuffix {
    /// Accepts an empty suffix or one that continues the base with `/` or `#`.
    ///
    /// # Errors
    /// Returns a description of the violation.
    pub fn new(suffix: String) -> Result<Self, &'static str> {
        if suffix.is_empty() || suffix.starts_with(['/', '#']) {
            Ok(Self(suffix))
        } else {
            Err("a unit-relative symbol continues its base with `/` or `#`")
        }
    }

    /// The suffix as written after `.`.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl RecordSymbol {
    fn parse(value: String) -> Result<Self, String> {
        if value.starts_with(SYMBOL_SCHEME) {
            SymbolFqdn::parse(&value)
                .map(Self::Full)
                .map_err(|error| error.to_string())
        } else {
            NamespaceSymbolPath::new(value)
                .map(Self::Namespace)
                .map_err(str::to_owned)
        }
    }

    fn render(&self) -> &str {
        match self {
            Self::Namespace(path) => path.as_str(),
            Self::Full(id) => id.as_str(),
        }
    }
}

impl UnitRecordSymbol {
    /// Reads one written form: `.`-led relative to the unit's base, a scheme-led whole
    /// identity, or else a path from the namespace's language segment.
    ///
    /// # Errors
    /// Returns a description of the violation.
    pub fn parse(value: String) -> Result<Self, String> {
        if let Some(suffix) = value.strip_prefix(UNIT_SYMBOL_MARK) {
            UnitSymbolSuffix::new(suffix.to_owned())
                .map(Self::Unit)
                .map_err(str::to_owned)
        } else {
            RecordSymbol::parse(value).map(|symbol| match symbol {
                RecordSymbol::Namespace(path) => Self::Namespace(path),
                RecordSymbol::Full(id) => Self::Full(id),
            })
        }
    }
}

impl Serialize for NamespaceSymbolPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for NamespaceSymbolPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl Serialize for RecordSymbol {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.render())
    }
}

impl<'de> Deserialize<'de> for RecordSymbol {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

impl std::fmt::Display for UnitRecordSymbol {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unit(suffix) => write!(formatter, "{UNIT_SYMBOL_MARK}{}", suffix.as_str()),
            Self::Namespace(path) => formatter.write_str(path.as_str()),
            Self::Full(id) => formatter.write_str(id.as_str()),
        }
    }
}

impl Serialize for UnitRecordSymbol {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for UnitRecordSymbol {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::parse(String::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

fn identity_path() -> String {
    format!("{IDENTITY_PATH_CHARACTER}+(?:/{IDENTITY_PATH_CHARACTER}+)*")
}

fn language_segment() -> &'static str {
    LANGUAGE_IDENTITY_PATTERN
        .strip_prefix('^')
        .and_then(|pattern| pattern.strip_suffix('$'))
        .expect("the language pattern is anchored")
}

impl JsonSchema for NamespaceSymbolPath {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "NamespaceSymbolPath".into()
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        let path = identity_path();
        json_schema!({
            "type": "string",
            "pattern": format!("^{}/{path}(?:#{path})?$", language_segment()),
        })
    }
}

impl JsonSchema for RecordSymbol {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "RecordSymbol".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        json_schema!({"anyOf": [
            generator.subschema_for::<NamespaceSymbolPath>(),
            generator.subschema_for::<SymbolFqdn>(),
        ]})
    }
}

impl JsonSchema for UnitRecordSymbol {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "UnitRecordSymbol".into()
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let path = identity_path();
        json_schema!({"anyOf": [
            {"type": "string", "pattern": format!("^\\.(?:/{path})?(?:#{path})?$")},
            generator.subschema_for::<NamespaceSymbolPath>(),
            generator.subschema_for::<SymbolFqdn>(),
        ]})
    }
}

#[cfg(test)]
mod tests {
    use super::{NamespaceSymbolPath, RecordSymbol, UnitRecordSymbol, UnitSourceContent};

    fn unit(value: &str) -> Result<UnitRecordSymbol, serde_json::Error> {
        serde_json::from_value(serde_json::json!(value))
    }

    #[test]
    fn record_symbols_read_each_form_and_write_it_back() {
        for value in [".", "./inner", ".#leaf", "./inner#leaf", "python/demo#leaf"] {
            let symbol = unit(value).expect(value);
            assert_eq!(serde_json::to_value(&symbol).expect(value), value);
        }
        let full = "rift://symbol/stdlib/cpython/~/python/builtins#len";
        assert!(matches!(
            unit(full).expect("full"),
            UnitRecordSymbol::Full(_)
        ));
        assert!(matches!(
            serde_json::from_value::<RecordSymbol>(serde_json::json!(full)).expect("full"),
            RecordSymbol::Full(_)
        ));
    }

    #[test]
    fn record_symbols_refuse_ambiguous_spellings() {
        for value in [
            ".x",
            "..",
            "~",
            "python",
            "Python/demo",
            "/demo",
            "rift://symbol/bogus",
        ] {
            assert!(unit(value).is_err(), "{value}");
        }
        assert!(serde_json::from_value::<RecordSymbol>(serde_json::json!(".")).is_err());
        assert!(
            serde_json::from_value::<NamespaceSymbolPath>(serde_json::json!(
                "rift://symbol/pypi/demo/~/python/demo"
            ))
            .is_err()
        );
    }

    #[test]
    fn unit_source_content_is_written_only_as_true() {
        assert_eq!(
            serde_json::to_value(UnitSourceContent).expect("marker"),
            true
        );
        assert!(serde_json::from_value::<UnitSourceContent>(serde_json::json!(true)).is_ok());
        assert!(serde_json::from_value::<UnitSourceContent>(serde_json::json!(false)).is_err());
    }
}
