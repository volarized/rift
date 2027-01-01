//! The canonical package publication: the logical package index one analyzer run emits.
//!
//! A [`PackagePublication`] is what a package analyzer produces from one package's source
//! bytes and nothing else. Global ingestion derives the global index's searchable rows
//! from it, so physical storage may change while this model does not.
//!
//! Every collection is in stable identity order. The package release and source path
//! identify files; symbol addresses and source ranges identify declarations.
//! A package index stores a publication as a [`PackageRecordFile`]: an RFC 8785 canonical
//! artifact that groups records by source unit and addresses each unit by its
//! package-relative path. `rift_core::package_records` writes and reads it.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

mod artifact;
mod byte_map;
pub use byte_map::{SourceByteMap, SourceEncoding};
mod record_form;
pub use artifact::{PackageArtifact, WheelTag, python_identifier_is_valid};
pub use record_form::{
    NamespaceSymbolPath, PackageDeclarationRecord, PackageDocumentRecord, PackageEdgeRecord,
    PackageObjectRecord, PackageOccurrenceRecord, PackageRecordCounts, PackageRecordFile,
    PackageRecordHeader, PackageRecordLists, PackageUnitRecord, RecordRange, RecordSymbol,
    RecordTargetRevision, UnitRecordSymbol, UnitSourceContent, UnitSymbolSuffix,
};

pub use crate::stored_edge::StoredEdge;

use crate::documentation::DocumentationIndex;
use crate::identity::SymbolNamespace;
use crate::producer::FactProducer;
use crate::read::{
    DerivationRevision, Language, ProjectPath, SourceAddress, Symbol, SymbolAddress, SymbolOrigin,
    TextRange,
};
use crate::revision::Revision;

/// Default bytes one record's retained source may hold.
pub const PACKAGE_SOURCE_BYTES_MAX: u32 = 1 << 20;
/// Largest supported retained source, matching the package archive member ceiling.
pub const PACKAGE_SOURCE_BYTES_CEILING: u32 = 64 << 20;

/// Most source units one publication record may declare.
pub const PACKAGE_UNITS_CEILING: u32 = 5_000_000;
/// Most declarations one publication record may declare.
pub const PACKAGE_SYMBOLS_CEILING: u32 = 50_000_000;
/// Most search documents one publication record may declare.
pub const PACKAGE_DOCUMENTS_CEILING: u32 = PACKAGE_UNITS_CEILING + PACKAGE_SYMBOLS_CEILING;
/// Most identifier terms one search document may declare.
pub const PACKAGE_IDENTIFIER_TERMS_CEILING: u32 = 65_536;

/// One package or runtime namespace's analyzed source, as the analyzer publishes it.
///
/// `Eq` is not derived: [`PackageSymbol`] is not `Eq`.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackagePublication {
    /// The origin and serial of the analyzer build that produced the publication.
    pub analyzer_revision: DerivationRevision,
    /// The target triple selected for conditional Rust items. Absent without a selected target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The Cargo library name used in Rust paths, when the package declares a library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    /// Defining package, runtime, or compiler namespace. It names no version: every symbol FQDN
    /// and source unit of the publication carries this namespace across releases.
    pub namespace: SymbolNamespace,
    /// The one release this publication analyzed, a release revision of `namespace`, as
    /// `pkg:cargo/demo@1.0.0`.
    pub revision: Revision,
    /// Every analyzed source unit, in unit identity order.
    #[schemars(length(max = 5_000_000))]
    pub units: Vec<PackageSourceUnit>,
    /// Every normalized logical object, including objects omitted from public directories.
    /// Unresolved objects retain their facts with no ID. Artifact consumers enforce aggregate
    /// and complete-record byte bounds before parsing and restoration. Public directories
    /// apply the public character bound separately.
    #[schemars(
        schema_with = "crate::schema::artifact_objects_schema",
        length(max = 50_000_000)
    )]
    pub objects: Vec<Symbol>,
    /// Established source bindings, by symbol, with Rust definitions first and other languages in unit and range order.
    #[schemars(length(max = 50_000_000))]
    pub declarations: Vec<PackageSymbol>,
    /// Normalized edges, preserving their source occurrences and derivation, in
    /// [`StoredEdge::stored_order`]. An edge an external producer wrote names it in
    /// `producer`.
    pub edges: Vec<StoredEdge>,
    /// Places a unit's source names a symbol, in unit, range, symbol, and producer order. Absent when
    /// no producer covered occurrences.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub occurrences: Vec<PackageOccurrence>,
    /// Selected immutable artifact when the caller established its identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<PackageArtifact>,
    /// Every search document, in document identity order.
    #[schemars(length(max = 55_000_000))]
    pub documents: Vec<PackageDocument>,
    /// Documentation facts over the selected source units.
    pub documentation: DocumentationIndex,
    /// What the analyzer could not do, in the order it met each. Absent when the run
    /// analyzed every selected file whole.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<PackageAnalysisWarning>,
}

/// One place a unit's source names a symbol.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageOccurrence {
    /// The symbol the source names at `range`.
    pub symbol: SymbolAddress,
    /// The unit carrying the occurrence.
    pub unit: SourceAddress,
    /// The occurrence's byte range inside its unit. It resolves to a syntax element of the
    /// unit.
    pub range: TextRange,
    /// The exact target contribution established by the resolver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_source: Option<crate::read::SourceUnitSpan>,
    /// The package or runtime release selected for the target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_revision: Option<crate::revision::Revision>,
    /// The external producer that found the occurrence. Absent when the built-in analyzer
    /// found it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producer: Option<FactProducer>,
}

/// One analyzed file of a package.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageSourceUnit {
    /// Published ranges count UTF-8 bytes. Absent when they already address original bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub utf8_to_original: Option<SourceByteMap>,
    /// The unit this file is filed under.
    pub unit: SourceAddress,
    /// The file's path relative to the package root.
    pub path: ProjectPath,
    /// The language whose provider parsed it.
    pub language: Language,
    /// The file's source, cut at the analyzer's retained-source bound.
    #[schemars(length(max = 67_108_864))]
    pub source: String,
    /// Whether `source` holds the whole file. `false` means the bytes were cut at the
    /// bound.
    pub source_complete: bool,
}

/// One declaration a package's source carries.
///
/// `Eq` is not derived: [`Signature`](crate::read::Signature) carries a confidence value,
/// so it is not `Eq`.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageSymbol {
    /// The declaration's identity.
    pub symbol: SymbolAddress,
    /// Where the declaration came from: the package, and whether it was authored.
    pub origin: SymbolOrigin,
    /// The unit the declaration was read from.
    pub unit: SourceAddress,
    /// The declaration's UTF-8 byte range inside its decoded unit.
    /// See `PackageSourceUnit::original_range`.
    pub range: TextRange,
    /// The grammar kind of the declaration's item syntax element, the syntax element spanning `range`,
    /// as `function_item`. Absent when the syntax provider names no item syntax element for the
    /// declaration.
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
    /// Comments on a Rust implementation that belong only to this declaration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub implementation_documentation: Option<Box<[crate::read::Documentation]>>,
    /// The declaration's own source, cut at the analyzer's retained-source bound.
    #[schemars(length(max = 67_108_864))]
    pub source: String,
    /// Whether `source` holds the whole declaration.
    pub source_complete: bool,
    /// Whether the declaration is public under its language's own rules. A consumer
    /// answering a package read serves public declarations alone.
    pub public: bool,
}

/// What one search document ranks.
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, JsonSchema, Ord, PartialEq, PartialOrd, Serialize,
)]
#[serde(rename_all = "snake_case")]
pub enum PackageDocumentKind {
    /// One public declaration.
    Symbol,
    /// One selected file, ranked by its content.
    File,
}

/// One searchable record, carrying the fields a ranking reads.
///
/// A field a provider does not supply is absent rather than filled from a neighbor: an
/// absent signature is an absent signature, never the declaration source repeated.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PackageDocument {
    /// The document's stable key: the symbol FQDN for a declaration, the unit
    /// identity for a file.
    pub identity: String,
    /// What the document ranks.
    pub kind: PackageDocumentKind,
    /// The unit the document was built from.
    pub unit: SourceAddress,
    /// The language whose provider parsed the unit.
    pub language: Language,
    /// Logical namespace of the document, across releases.
    pub namespace: SymbolNamespace,
    /// The declaration name, or the file name including its extension.
    pub name: String,
    /// The container-qualified name. Absent on a file document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualified_name: Option<String>,
    /// The words `name` and `qualified_name` split into on case and separator boundaries,
    /// lowercased, deduplicated, in first-seen order, at most
    /// [`PACKAGE_IDENTIFIER_TERMS_CEILING`] of them. Kept apart from the names so a ranking
    /// counts each term once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(length(max = 65_536))]
    pub identifier_terms: Vec<String>,
    /// The rendered signature, when the declaration has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    /// The attached documentation body, when the grammar attaches any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<String>,
    /// The declaration's own source. Absent on a file document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 67_108_864))]
    pub declaration_source: Option<String>,
    /// The file's content. Absent on a symbol document.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(max = 67_108_864))]
    pub file_content: Option<String>,
}

/// What an analyzer run could not do.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(
    tag = "code",
    deny_unknown_fields,
    rename_all = "snake_case",
    try_from = "warning::WarningInput"
)]
#[schemars(!try_from, transform = crate::schema::pair_identity_unresolved_source)]
pub enum PackageAnalysisWarning {
    /// The parser could not read parts of the file. Calls there may be missing.
    SyntaxError {
        /// File relative to the package root.
        path: ProjectPath,
        /// Byte ranges of errors and positions of missing tokens.
        places: Vec<TextRange>,
    },
    /// A retained object has no established identity, so its source binding cannot enter
    /// the exact declaration directory.
    IdentityUnresolved {
        /// Physical source unit carrying the retained facts.
        #[serde(skip_serializing_if = "Option::is_none")]
        unit: Option<SourceAddress>,
        /// Original declaration range in that unit.
        #[serde(skip_serializing_if = "Option::is_none")]
        range: Option<TextRange>,
        /// Qualified name captured by the provider.
        qualified_name: String,
    },
    /// One public object was left out because a field exceeds its enforced bound.
    /// Original source and provider facts remain retained.
    ObjectUnavailable {
        /// Physical source unit carrying the retained facts, when one exists.
        #[serde(skip_serializing_if = "Option::is_none")]
        unit: Option<SourceAddress>,
        /// Original declaration range in that unit.
        #[serde(skip_serializing_if = "Option::is_none")]
        range: Option<TextRange>,
        /// Qualified name captured by the provider.
        qualified_name: String,
        /// Public field that exceeds its enforced bound.
        #[schemars(length(min = 1, max = 128))]
        field: String,
        /// Enforced bound for that field, in the field's advertised units.
        #[schemars(range(min = 1_u64))]
        bound: u64,
    },
    /// One selected file was left out: no shipped provider parses its extension, its
    /// bytes are not valid UTF-8, or its parse was refused.
    UnitUnavailable {
        /// The file the analyzer left out, relative to the package root.
        path: ProjectPath,
        /// Why it was left out - prose for a reader; nothing keys on it.
        #[schemars(length(max = 4096))]
        detail: String,
    },
    /// A record's retained source was cut at the analyzer's bound. The record's own
    /// digest still covers the whole content it was built from.
    SourceTruncated {
        /// The file whose source was cut.
        path: ProjectPath,
        /// Bytes the record did not retain.
        dropped: u64,
    },
    /// The run reached a collection bound and stopped there, so records past it are
    /// absent from this publication.
    PublicationTruncated {
        /// The collection that reached its bound: `units`, `symbols`, or `documents`.
        #[schemars(length(max = 64))]
        collection: String,
        /// The bound the collection stopped at.
        bound: u64,
    },
}

pub(crate) mod warning;

mod facts;

#[cfg(test)]
mod tests {
    use super::{
        PACKAGE_DOCUMENTS_CEILING, PACKAGE_IDENTIFIER_TERMS_CEILING, PACKAGE_SOURCE_BYTES_CEILING,
        PACKAGE_SYMBOLS_CEILING, PACKAGE_UNITS_CEILING, PackageAnalysisWarning,
        PackageDocumentKind, PackagePublication,
    };
    use crate::read::ProjectPath;
    use serde_json::json;

    /// `#[schemars(length(max = ...))]` takes only literals, so this pins every literal
    /// the publication advertises back to the constant that states what it means.
    #[test]
    fn test_publication_schema_bounds_equal_the_enforced_constants() {
        let schema =
            serde_json::to_value(schemars::schema_for!(PackagePublication)).expect("schema");
        let properties = &schema["properties"];
        let cases = [
            (
                "units",
                &properties["units"]["maxItems"],
                PACKAGE_UNITS_CEILING,
            ),
            (
                "objects",
                &properties["objects"]["maxItems"],
                PACKAGE_SYMBOLS_CEILING,
            ),
            (
                "declarations",
                &properties["declarations"]["maxItems"],
                PACKAGE_SYMBOLS_CEILING,
            ),
            (
                "documents",
                &properties["documents"]["maxItems"],
                PACKAGE_DOCUMENTS_CEILING,
            ),
        ];
        for (field, found, expected) in cases {
            assert_eq!(*found, json!(expected), "{field}");
        }
        for (record, field) in [
            ("PackageSourceUnit", "source"),
            ("PackageSymbol", "source"),
            ("PackageDocument", "declaration_source"),
            ("PackageDocument", "file_content"),
        ] {
            let property = &schema["$defs"][record]["properties"][field];
            let retained = property["anyOf"]
                .as_array()
                .and_then(|variants| variants.iter().find(|variant| variant["type"] == "string"))
                .unwrap_or(property);
            assert_eq!(
                retained["maxLength"],
                json!(PACKAGE_SOURCE_BYTES_CEILING),
                "{record}.{field} carries the supported retained-source bound"
            );
        }
        let document = &schema["$defs"]["PackageDocument"]["properties"];
        assert_eq!(
            document["identifier_terms"]["maxItems"],
            json!(PACKAGE_IDENTIFIER_TERMS_CEILING),
            "the ranking terms carry the bound the analyzer cuts them at"
        );
    }

    /// Every bound the publication advertises is one the analyzer holds to. A field
    /// carrying whatever a grammar produced advertises none, so a publication Rift
    /// produces validates against the schema Rift serves.
    #[test]
    fn test_no_record_field_advertises_an_unenforced_length() {
        let schema =
            serde_json::to_value(schemars::schema_for!(PackagePublication)).expect("schema");
        let cases = [(
            "PackageDocument",
            [
                "identity",
                "name",
                "qualified_name",
                "signature",
                "documentation",
            ]
            .as_slice(),
        )];
        for (model, fields) in cases {
            let properties = &schema["$defs"][model]["properties"];
            for field in fields {
                assert!(properties.get(field).is_some(), "{model}.{field} exists");
                assert!(
                    properties[field]["maxLength"].is_null(),
                    "{model}.{field} advertises a length nothing enforces: {properties:#}"
                );
            }
        }
        assert!(
            schema["properties"]["objects"]["items"]["properties"]["name"]["maxLength"].is_null(),
            "artifact complete-record byte bounds remain independent of public character bounds"
        );
    }

    #[test]
    fn test_document_kind_spells_symbol_and_file() {
        for (kind, spelling) in [
            (PackageDocumentKind::Symbol, "symbol"),
            (PackageDocumentKind::File, "file"),
        ] {
            assert_eq!(
                serde_json::to_value(kind).expect("serialize"),
                json!(spelling)
            );
        }
    }

    #[test]
    fn test_analysis_warning_round_trips_under_its_code_tag() {
        let warning = PackageAnalysisWarning::SourceTruncated {
            path: ProjectPath("src/lib.rs".to_owned()),
            dropped: 12,
        };
        let wire = json!({
            "code": "source_truncated",
            "path": "src/lib.rs",
            "dropped": 12,
        });
        assert_eq!(serde_json::to_value(&warning).expect("serialize"), wire);
        let parsed: PackageAnalysisWarning = serde_json::from_value(wire).expect("deserialize");
        assert_eq!(parsed, warning);
    }
}
