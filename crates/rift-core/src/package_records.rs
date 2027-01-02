//! Writes a [`PackagePublication`] as a [`PackageRecordFile`] and reads it back.
//!
//! The artifact is RFC 8785 canonical JSON, so `header` precedes `records`: a reader checks
//! the record counts before it decodes a record, then decodes one
//! unit block or object at a time. The header carries the package release; each unit
//! carries its package-relative path and the structural addresses of its rows.
//!
//! [`PackageRecordFile`]: rift_protocol::index::PackageRecordFile

use std::collections::{BTreeMap, BTreeSet};

use rift_error::{RiftError, errors};
use rift_protocol::canonical::canonical_json;
use rift_protocol::identity::{SourceAddress, SourceTarget, SymbolNamespace};
use rift_protocol::index::{
    NamespaceSymbolPath, PACKAGE_DOCUMENTS_CEILING, PACKAGE_SOURCE_BYTES_CEILING,
    PACKAGE_SYMBOLS_CEILING, PACKAGE_UNITS_CEILING, PackageDeclarationRecord, PackageDocument,
    PackageDocumentKind, PackageDocumentRecord, PackageEdgeRecord, PackageObjectRecord,
    PackageOccurrence, PackageOccurrenceRecord, PackagePublication, PackageRecordCounts,
    PackageRecordFile, PackageRecordHeader, PackageRecordLists, PackageSourceUnit, PackageSymbol,
    PackageUnitRecord, RecordRange, RecordSymbol, RecordTargetRevision, StoredEdge,
    UnitRecordSymbol, UnitSourceContent, UnitSymbolSuffix,
};
use rift_protocol::read::{
    PackageIdentity, RuntimeIdentity, SourceKind, SourceLocationKind, SourceUnitSpan, Symbol,
    SymbolAddress, SymbolKind, SymbolOrigin, TextRange,
};
use rift_protocol::revision::Revision;
use serde::Deserialize;
use serde_json::value::RawValue;

#[cfg(test)]
mod tests;

/// Writes `publication` as one canonical [`PackageRecordFile`] artifact.
///
/// [`PackageRecordFile`]: rift_protocol::index::PackageRecordFile
///
/// # Errors
/// Refuses edges out of [`StoredEdge::stored_order`], a row that
/// names an absent source unit, a unit identity its path contradicts, or counts beyond
/// their bounds.
pub fn encode_package_publication(publication: &PackagePublication) -> Result<String, RiftError> {
    if !publication
        .edges
        .is_sorted_by(|left, right| left.stored_order(right).is_le())
    {
        return Err(invalid("publication edges are out of their stored order"));
    }
    let context = Context::new(&publication.namespace, &publication.revision)?;
    let mut blocks = UnitBlocks::new(publication, &context)?;
    for group in publication
        .declarations
        .chunk_by(|a, b| a.symbol == b.symbol)
    {
        for (index, declaration) in group.iter().enumerate() {
            let ordinal =
                u32::try_from(index).map_err(|_| invalid("declaration ordinal overflow"))?;
            blocks.declaration(declaration, ordinal, &context)?;
        }
    }
    let mut edges = Vec::new();
    for edge in &publication.edges {
        match &edge.occurrence {
            Some(occurrence) => {
                let index = blocks.slot(&occurrence.unit)?;
                let record = edge_record(edge, &context, |id| {
                    context.unit_symbol(id, blocks.bases[index].as_ref())
                })?;
                blocks.records[index].edges.push(record);
            }
            None => edges.push(edge_record(edge, &context, |id| context.record_symbol(id))?),
        }
    }
    for occurrence in &publication.occurrences {
        blocks.occurrence(occurrence, &context)?;
    }
    for document in &publication.documents {
        blocks.document(document, &context)?;
    }
    let counts = PackageRecordCounts {
        units: count(publication.units.len()),
        objects: count(publication.objects.len()),
        declarations: count(publication.declarations.len()),
        edges: count(publication.edges.len()),
        occurrences: count(publication.occurrences.len()),
        documents: count(publication.documents.len()),
    };
    validate_counts(&counts)?;
    let file = PackageRecordFile {
        header: PackageRecordHeader {
            analyzer_revision: publication.analyzer_revision.clone(),
            target: publication.target.clone(),
            library: publication.library.clone(),
            namespace: publication.namespace.clone(),
            revision: publication.revision.clone(),

            artifact: publication.artifact.clone(),
            documentation: publication.documentation.clone(),
            warnings: publication.warnings.clone(),
            counts,
            source_bytes: blocks.source_bytes,
        },
        records: PackageRecordLists {
            units: blocks.records,
            objects: publication
                .objects
                .iter()
                .map(|object| object_record(object, &context))
                .collect(),
            edges,
        },
    };
    canonical_json(&file).map_err(|error| json_error(&error))
}

/// Reads a canonical [`PackageRecordFile`] artifact and restores its logical publication.
///
/// Callers apply their artifact byte bound before decoding. Edges are restored in
/// [`StoredEdge::stored_order`], declarations in symbol and ordinal order, occurrences
/// in unit, range, symbol, and producer order, and documents in kind and identity order.
///
/// [`PackageRecordFile`]: rift_protocol::index::PackageRecordFile
///
/// # Errors
/// Refuses a file without a leading header, counts beyond their bounds or other than the records,
/// and a record whose symbol, unit, range,
/// or source the publication cannot restore.
pub fn decode_package_publication(bytes: &[u8]) -> Result<PackagePublication, RiftError> {
    if !bytes.starts_with(b"{\"header\":") {
        return Err(invalid(
            "publication record file does not start with its header",
        ));
    }
    let FrameInput { header, records } =
        serde_json::from_slice(bytes).map_err(|error| json_error(&error))?;
    validate_counts(&header.counts)?;
    let context = Context::new(&header.namespace, &header.revision)?;
    let lists: ListsInput<'_> =
        serde_json::from_str(records.get()).map_err(|error| json_error(&error))?;
    if count(lists.units.len()) != header.counts.units
        || count(lists.objects.len()) != header.counts.objects
        || count(lists.edges.len()) > header.counts.edges
    {
        return Err(invalid("publication record counts differ"));
    }
    let mut restored = Restored::default();
    for raw in lists.objects {
        restored.objects.push(object(decode(raw)?, &context)?);
    }
    for raw in lists.edges {
        let record: PackageEdgeRecord<RecordSymbol> = decode(raw)?;
        if record.occurrence.is_some() {
            return Err(invalid("top-level edge has a source occurrence"));
        }
        restored.edges.push(edge(record, None, &context, |symbol| {
            context.symbol(symbol)
        })?);
    }
    let mut units = BTreeSet::new();
    for raw in lists.units {
        restored.unit(decode(raw)?, &header.namespace, &context, &mut units)?;
    }
    if restored.counts() != header.counts || restored.source_bytes != header.source_bytes {
        return Err(invalid("publication record counts differ"));
    }
    let publication = restored.publication(header)?;
    publication.validate_facts()?;
    Ok(publication)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameInput<'input> {
    header: PackageRecordHeader,
    #[serde(borrow)]
    records: &'input RawValue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListsInput<'input> {
    #[serde(borrow)]
    units: Vec<&'input RawValue>,
    #[serde(borrow)]
    objects: Vec<&'input RawValue>,
    #[serde(borrow)]
    edges: Vec<&'input RawValue>,
}

fn invalid(violation: &'static str) -> RiftError {
    errors::analysis::package_artifact_invalid()
        .field("records")
        .violation(violation)
        .error()
}

fn json_error(error: &serde_json::Error) -> RiftError {
    errors::analysis::package_artifact_invalid()
        .field("records")
        .violation(format!(
            "invalid publication JSON on line {} at column {}",
            error.line(),
            error.column()
        ))
        .error()
}

fn decode<'de, T: Deserialize<'de>>(raw: &'de RawValue) -> Result<T, RiftError> {
    serde_json::from_str(raw.get()).map_err(|error| json_error(&error))
}

fn count(length: usize) -> u64 {
    u64::try_from(length).unwrap_or(u64::MAX)
}

fn validate_counts(counts: &PackageRecordCounts) -> Result<(), RiftError> {
    if counts.units > u64::from(PACKAGE_UNITS_CEILING)
        || counts.objects > u64::from(PACKAGE_SYMBOLS_CEILING)
        || counts.declarations > u64::from(PACKAGE_SYMBOLS_CEILING)
        || counts.documents > u64::from(PACKAGE_DOCUMENTS_CEILING)
    {
        return Err(invalid("publication record counts exceed their bounds"));
    }
    Ok(())
}

/// The publication facts a compact record inherits from its header.
struct Context {
    prefix: String,
    origin: SymbolOrigin,
    revision: Revision,
}

impl Context {
    fn new(owner: &SymbolNamespace, revision: &Revision) -> Result<Self, RiftError> {
        if owner.validate().is_err() || !revision.answers_for(owner) {
            return Err(invalid("publication revision belongs to another owner"));
        }
        let version = revision
            .release_version()
            .ok_or_else(|| invalid("publication does not name a release"))?
            .to_owned();
        let (location, package, runtime) = match owner {
            SymbolNamespace::Package {
                manager,
                registry,
                name,
            } => (
                SourceLocationKind::Dependency,
                Some(PackageIdentity {
                    manager: manager.clone(),
                    registry: registry.clone(),
                    name: name.clone(),
                    version,
                }),
                None,
            ),
            SymbolNamespace::Runtime { runtime } => (
                SourceLocationKind::Stdlib,
                None,
                Some(RuntimeIdentity {
                    runtime: runtime.clone(),
                    version,
                }),
            ),
            _ => return Err(invalid("publication owner is not a release owner")),
        };
        Ok(Self {
            prefix: rift_protocol::identity::SYMBOL_URI_PREFIX.to_owned(),
            revision: revision.clone(),
            origin: SymbolOrigin {
                location: Some(location),
                package,
                runtime,
                source_kind: SourceKind::Authored,
            },
        })
    }

    fn record_revision(&self, revision: &Revision) -> RecordTargetRevision {
        if revision == &self.revision {
            RecordTargetRevision::Publication
        } else {
            RecordTargetRevision::Exact(revision.clone())
        }
    }

    fn target_revision(&self, revision: RecordTargetRevision) -> Revision {
        match revision {
            RecordTargetRevision::Publication => self.revision.clone(),
            RecordTargetRevision::Exact(revision) => revision,
        }
    }

    fn namespace_path(&self, id: &SymbolAddress) -> Option<NamespaceSymbolPath> {
        let path = id.as_str().strip_prefix(&self.prefix)?;
        NamespaceSymbolPath::new(path.to_owned()).ok()
    }

    fn record_symbol(&self, id: &SymbolAddress) -> RecordSymbol {
        self.namespace_path(id)
            .map_or_else(|| RecordSymbol::Full(id.clone()), RecordSymbol::Namespace)
    }

    fn unit_symbol(&self, id: &SymbolAddress, base: Option<&SymbolAddress>) -> UnitRecordSymbol {
        if let Some(suffix) = base
            .and_then(|base| id.as_str().strip_prefix(base.as_str()))
            .and_then(|suffix| UnitSymbolSuffix::new(suffix.to_owned()).ok())
        {
            return UnitRecordSymbol::Unit(suffix);
        }
        match self.record_symbol(id) {
            RecordSymbol::Namespace(path) => UnitRecordSymbol::Namespace(path),
            RecordSymbol::Full(id) => UnitRecordSymbol::Full(id),
        }
    }

    fn owned(&self, path: &NamespaceSymbolPath) -> Result<SymbolAddress, RiftError> {
        SymbolAddress::parse(&format!("{}{}", self.prefix, path.as_str()))
    }

    fn symbol(&self, symbol: &RecordSymbol) -> Result<SymbolAddress, RiftError> {
        match symbol {
            RecordSymbol::Namespace(path) => self.owned(path),
            RecordSymbol::Full(id) => Ok(id.clone()),
        }
    }

    fn unit_symbol_id(
        &self,
        symbol: &UnitRecordSymbol,
        base: Option<&SymbolAddress>,
    ) -> Result<SymbolAddress, RiftError> {
        match symbol {
            UnitRecordSymbol::Unit(suffix) => {
                let base = base.ok_or_else(|| invalid("unit-relative symbol has no base"))?;
                SymbolAddress::parse(&format!("{}{}", base.as_str(), suffix.as_str()))
            }
            UnitRecordSymbol::Namespace(path) => self.owned(path),
            UnitRecordSymbol::Full(id) => Ok(id.clone()),
        }
    }
}

fn record_range(range: &TextRange) -> Result<RecordRange, RiftError> {
    let length = range
        .end
        .checked_sub(range.start)
        .ok_or_else(|| invalid("range is reversed"))?;
    Ok(RecordRange(range.start, length))
}

fn text_range(RecordRange(start, length): RecordRange) -> Result<TextRange, RiftError> {
    let end = start
        .checked_add(length)
        .ok_or_else(|| invalid("range end exceeds its bound"))?;
    Ok(TextRange { start, end })
}

fn source_at<'source>(source: &'source str, range: &TextRange) -> Option<&'source str> {
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    source.get(start..end)
}

fn validate_byte_map(unit: &PackageSourceUnit) -> Result<(), RiftError> {
    if unit.source_complete
        && crate::source_text::byte_map(std::path::Path::new(&unit.path.0), &unit.source)?
            != unit.utf8_to_original
    {
        return Err(invalid("unit byte map disagrees with its decoded source"));
    }
    let Some(map) = &unit.utf8_to_original else {
        return Ok(());
    };
    if !map.matches_prefix(&unit.source) {
        return Err(invalid("unit byte map disagrees with its decoded source"));
    }
    Ok(())
}

fn add_source_bytes(
    total: u64,
    source: &str,
    map: Option<&rift_protocol::index::SourceByteMap>,
) -> Result<u64, RiftError> {
    let bytes = count(source.len());
    if bytes > u64::from(PACKAGE_SOURCE_BYTES_CEILING) {
        return Err(invalid("unit source byte count exceeds its bound"));
    }
    total
        .checked_add(bytes)
        .and_then(|n| {
            n.checked_add(map.map_or(0, rift_protocol::index::SourceByteMap::charged_bytes))
        })
        .ok_or_else(|| invalid("publication source byte count exceeds its bound"))
}

fn validate_unit_path(id: &SourceAddress, path: &str) -> Result<(), RiftError> {
    if matches!(id.target(), SourceTarget::Path(original) if original == path) {
        Ok(())
    } else {
        Err(invalid("source unit path differs from its identity"))
    }
}

/// The unit blocks an encoder fills, with the context each block's rows share.
struct UnitBlocks {
    records: Vec<PackageUnitRecord>,
    by_unit: BTreeMap<SourceAddress, usize>,
    bases: Vec<Option<SymbolAddress>>,
    origins: Vec<SymbolOrigin>,
    source_bytes: u64,
}

impl UnitBlocks {
    fn new(publication: &PackagePublication, context: &Context) -> Result<Self, RiftError> {
        let bases = unit_bases(publication, context);
        let origins = unit_origins(publication);
        let mut blocks = Self {
            records: Vec::with_capacity(publication.units.len()),
            by_unit: BTreeMap::new(),
            bases: Vec::with_capacity(publication.units.len()),
            origins: Vec::with_capacity(publication.units.len()),
            source_bytes: 0,
        };
        for (index, unit) in publication.units.iter().enumerate() {
            validate_byte_map(unit)?;
            let PackageSourceUnit {
                utf8_to_original,
                unit: id,
                path,
                language,

                source,
                source_complete,
            } = unit;
            let derived = SourceAddress::released_file(&publication.namespace, &path.0)
                .is_ok_and(|derived| derived == *id);
            if !derived {
                validate_unit_path(id, &path.0)?;
            }
            if blocks.by_unit.insert(id.clone(), index).is_some() {
                return Err(invalid("publication repeats a source unit"));
            }
            blocks.source_bytes =
                add_source_bytes(blocks.source_bytes, source, utf8_to_original.as_ref())?;
            let base = bases.get(id).cloned();
            let origin = origins
                .get(id)
                .cloned()
                .flatten()
                .filter(|origin| *origin != context.origin);
            blocks.records.push(PackageUnitRecord {
                utf8_to_original: utf8_to_original.clone(),
                unit: (!derived).then(|| id.clone()),
                path: path.clone(),
                language: language.clone(),

                source: source.clone(),
                source_complete: *source_complete,
                base: base.as_ref().and_then(|base| context.namespace_path(base)),
                origin: origin.clone(),
                declarations: Vec::new(),
                edges: Vec::new(),
                occurrences: Vec::new(),
                documents: Vec::new(),
            });
            blocks.bases.push(base);
            blocks
                .origins
                .push(origin.unwrap_or_else(|| context.origin.clone()));
        }
        Ok(blocks)
    }

    fn slot(&self, unit: &SourceAddress) -> Result<usize, RiftError> {
        self.by_unit
            .get(unit)
            .copied()
            .ok_or_else(|| invalid("record source unit is absent"))
    }

    fn declaration(
        &mut self,
        declaration: &PackageSymbol,
        ordinal: u32,
        context: &Context,
    ) -> Result<(), RiftError> {
        let PackageSymbol {
            symbol,
            origin,
            unit,
            range,
            syntax_element_kind,
            line,
            signature_indices,
            type_indices,
            documentation_indices,
            implementation_documentation,
            source,
            source_complete,
            public,
        } = declaration;
        let index = self.slot(unit)?;
        let block = &self.records[index];
        let held = *source_complete
            && block.source_complete
            && source_at(&block.source, range) == Some(source.as_str());
        let record = PackageDeclarationRecord {
            ordinal,
            symbol: context.unit_symbol(symbol, self.bases[index].as_ref()),
            origin: (*origin != self.origins[index]).then(|| origin.clone()),
            range: record_range(range)?,
            syntax_element_kind: syntax_element_kind.clone(),
            line: *line,
            signature_indices: signature_indices.clone(),
            type_indices: type_indices.clone(),
            documentation_indices: documentation_indices.clone(),
            implementation_documentation: implementation_documentation.clone(),
            source: (!held).then(|| source.clone()),
            source_complete: *source_complete,
            public: *public,
        };
        self.records[index].declarations.push(record);
        Ok(())
    }

    fn occurrence(
        &mut self,
        occurrence: &PackageOccurrence,
        context: &Context,
    ) -> Result<(), RiftError> {
        let PackageOccurrence {
            symbol,
            unit,
            range,
            target_source,
            target_revision,
            producer,
        } = occurrence;
        let index = self.slot(unit)?;
        let record = PackageOccurrenceRecord {
            symbol: context.unit_symbol(symbol, self.bases[index].as_ref()),
            range: record_range(range)?,
            target_source: target_source.clone(),
            target_revision: target_revision
                .as_ref()
                .map(|revision| context.record_revision(revision)),
            producer: producer.clone(),
        };
        self.records[index].occurrences.push(record);
        Ok(())
    }

    fn document(&mut self, document: &PackageDocument, context: &Context) -> Result<(), RiftError> {
        let PackageDocument {
            identity,
            kind,
            unit,
            language,
            namespace: owner,

            name,
            qualified_name,
            identifier_terms,
            signature,
            documentation,
            declaration_source,
            file_content,
        } = document;
        let index = self.slot(unit)?;
        let (identity, from_unit) = match kind {
            PackageDocumentKind::Symbol => {
                let symbol = SymbolAddress::parse(identity)
                    .map_err(|_| invalid("symbol document identity is not a symbol"))?;
                let base = self.bases[index].as_ref();
                (Some(context.unit_symbol(&symbol, base).to_string()), false)
            }
            PackageDocumentKind::File => (
                (*identity != unit.to_string()).then(|| identity.clone()),
                file_content.as_ref() == Some(&self.records[index].source),
            ),
        };
        self.records[index].documents.push(PackageDocumentRecord {
            identity,
            kind: *kind,
            language: language.clone(),
            namespace: owner.clone(),

            name: name.clone(),
            qualified_name: qualified_name.clone(),
            identifier_terms: identifier_terms.clone(),
            signature: signature.clone(),
            documentation: documentation.clone(),
            declaration_source: declaration_source.clone(),
            file_content: if from_unit {
                None
            } else {
                file_content.clone()
            },
            file_content_from_unit: from_unit.then_some(UnitSourceContent),
        });
        Ok(())
    }
}

/// The module each unit's symbols extend: a module object whose one declaration spans the
/// whole complete unit, within the publication owner.
fn unit_bases<'publication>(
    publication: &'publication PackagePublication,
    context: &Context,
) -> BTreeMap<&'publication SourceAddress, SymbolAddress> {
    let complete: BTreeMap<_, _> = publication
        .units
        .iter()
        .filter(|unit| unit.source_complete)
        .map(|unit| (&unit.unit, unit.source.len()))
        .collect();
    let modules: BTreeSet<_> = publication
        .objects
        .iter()
        .filter(|object| object.kinds.contains(&SymbolKind::Module))
        .filter_map(|object| object.fqdn.as_ref())
        .collect();
    let mut bases = BTreeMap::<&SourceAddress, Option<&SymbolAddress>>::new();
    for declaration in &publication.declarations {
        let unit = &declaration.unit;
        if declaration.range.start != 0
            || usize::try_from(declaration.range.end).ok().as_ref() != complete.get(unit)
            || !modules.contains(&declaration.symbol)
            || context.namespace_path(&declaration.symbol).is_none()
        {
            continue;
        }
        bases
            .entry(unit)
            .and_modify(|previous| {
                if *previous != Some(&declaration.symbol) {
                    *previous = None;
                }
            })
            .or_insert(Some(&declaration.symbol));
    }
    bases
        .into_iter()
        .filter_map(|(unit, base)| Some((unit, base?.clone())))
        .collect()
}

/// The origin all declarations of a unit share, or `None` when they differ.
fn unit_origins(
    publication: &PackagePublication,
) -> BTreeMap<&SourceAddress, Option<SymbolOrigin>> {
    let mut origins = BTreeMap::<&SourceAddress, Option<SymbolOrigin>>::new();
    for declaration in &publication.declarations {
        origins
            .entry(&declaration.unit)
            .and_modify(|shared| {
                if shared.as_ref() != Some(&declaration.origin) {
                    *shared = None;
                }
            })
            .or_insert_with(|| Some(declaration.origin.clone()));
    }
    origins
}

fn object_record(object: &Symbol, context: &Context) -> PackageObjectRecord {
    let Symbol {
        fqdn,
        registry,
        language,
        name,
        kind,
        kinds,
        origin,
        container,
        modifiers,
        visibility,
        types,
        signatures,
        documentation,
        extensions,
        document_local,
    } = object;
    PackageObjectRecord {
        id: fqdn.as_ref().map(|fqdn| context.record_symbol(fqdn)),
        registry: registry.clone(),
        language: language.clone(),
        name: name.clone(),
        kind: kind.clone(),
        kinds: kinds.clone(),
        origin: (*origin != context.origin).then(|| origin.clone()),
        container: container.as_ref().map(|id| context.record_symbol(id)),
        modifiers: modifiers.clone(),
        visibility: visibility.clone(),
        types: types.clone(),
        signatures: signatures.clone(),
        documentation: documentation.clone(),
        extensions: extensions.clone(),
        document_local: *document_local,
    }
}

fn object(record: PackageObjectRecord, context: &Context) -> Result<Symbol, RiftError> {
    let PackageObjectRecord {
        id,
        registry,
        language,
        name,
        kind,
        kinds,
        origin,
        container,
        modifiers,
        visibility,
        types,
        signatures,
        documentation,
        extensions,
        document_local,
    } = record;
    Ok(Symbol {
        fqdn: id.map(|id| context.symbol(&id)).transpose()?,
        registry,
        language,
        name,
        kind,
        kinds,
        origin: origin.unwrap_or_else(|| context.origin.clone()),
        container: container.map(|id| context.symbol(&id)).transpose()?,
        modifiers,
        visibility,
        types,
        signatures,
        documentation,
        extensions,
        document_local,
    })
}

fn edge_record<S>(
    edge: &StoredEdge,
    context: &Context,
    symbol: impl Fn(&SymbolAddress) -> S,
) -> Result<PackageEdgeRecord<S>, RiftError> {
    let StoredEdge {
        from,
        kind,
        kinds,
        to,
        occurrence,
        target_source,
        target_revision,
        provider,
        derivation,
        confidence,
        producer,
        extensions,
    } = edge;
    Ok(PackageEdgeRecord {
        from: symbol(from),
        kind: kind.clone(),
        kinds: kinds.clone(),
        to: symbol(to),
        occurrence: occurrence
            .as_ref()
            .map(|span| record_range(&span.range))
            .transpose()?,
        target_source: target_source.clone(),
        target_revision: target_revision
            .as_ref()
            .map(|revision| context.record_revision(revision)),
        provider: *provider,
        derivation: *derivation,
        confidence: *confidence,
        producer: producer.clone(),
        extensions: extensions.clone(),
    })
}

fn edge<S>(
    record: PackageEdgeRecord<S>,
    unit: Option<&SourceAddress>,
    context: &Context,
    symbol: impl Fn(&S) -> Result<SymbolAddress, RiftError>,
) -> Result<StoredEdge, RiftError> {
    let PackageEdgeRecord {
        from,
        kind,
        kinds,
        to,
        occurrence,
        target_source,
        target_revision,
        provider,
        derivation,
        confidence,
        producer,
        extensions,
    } = record;
    let occurrence = match (unit, occurrence) {
        (Some(unit), Some(range)) => Some(SourceUnitSpan {
            unit: unit.clone(),
            range: text_range(range)?,
        }),
        (None, None) => None,
        (Some(_), None) => return Err(invalid("unit edge has no occurrence")),
        (None, Some(_)) => return Err(invalid("top-level edge has a source occurrence")),
    };
    Ok(StoredEdge {
        from: symbol(&from)?,
        kind,
        kinds,
        to: symbol(&to)?,
        occurrence,
        target_source,
        target_revision: target_revision.map(|revision| context.target_revision(revision)),
        provider,
        derivation,
        confidence,
        producer,
        extensions,
    })
}

/// The logical records a decoder restores, in the order it reads them.
#[derive(Default)]
struct Restored {
    units: Vec<PackageSourceUnit>,
    objects: Vec<Symbol>,
    declarations: Vec<PackageSymbol>,
    additional: Vec<(u32, PackageSymbol)>,
    edges: Vec<StoredEdge>,
    occurrences: Vec<PackageOccurrence>,
    documents: Vec<PackageDocument>,
    source_bytes: u64,
}

/// One decoded unit block's shared context.
struct Block<'block> {
    unit: &'block PackageSourceUnit,
    base: Option<&'block SymbolAddress>,
    origin: &'block SymbolOrigin,
}

impl Restored {
    fn unit(
        &mut self,
        record: PackageUnitRecord,
        owner: &SymbolNamespace,
        context: &Context,
        units: &mut BTreeSet<SourceAddress>,
    ) -> Result<(), RiftError> {
        let PackageUnitRecord {
            utf8_to_original,
            unit,
            path,
            language,

            source,
            source_complete,
            base,
            origin,
            declarations,
            edges,
            occurrences,
            documents,
        } = record;
        let derived = SourceAddress::released_file(owner, &path.0).ok();
        let id = match unit {
            Some(id) if derived.as_ref() == Some(&id) => {
                return Err(invalid("source unit writes the identity its path spells"));
            }
            Some(id) => {
                validate_unit_path(&id, &path.0)?;
                id
            }
            None => derived.ok_or_else(|| invalid("source unit path spells no identity"))?,
        };
        if !units.insert(id.clone()) {
            return Err(invalid("publication repeats a source unit"));
        }
        self.source_bytes =
            add_source_bytes(self.source_bytes, &source, utf8_to_original.as_ref())?;
        let unit = PackageSourceUnit {
            utf8_to_original,
            unit: id,
            path,
            language,

            source,
            source_complete,
        };

        validate_byte_map(&unit)?;
        let base = base.map(|base| context.owned(&base)).transpose()?;
        let origin = origin.unwrap_or_else(|| context.origin.clone());
        let block = Block {
            unit: &unit,
            base: base.as_ref(),
            origin: &origin,
        };
        for record in declarations {
            let ordinal = record.ordinal;
            let row = declaration(record, &block, context)?;
            if ordinal == 0 {
                self.declarations.push(row);
            } else {
                self.additional.push((ordinal, row));
            }
        }
        for record in edges {
            self.edges
                .push(edge(record, Some(&unit.unit), context, |symbol| {
                    context.unit_symbol_id(symbol, block.base)
                })?);
        }
        for record in occurrences {
            let PackageOccurrenceRecord {
                symbol,
                range,
                target_source,
                target_revision,
                producer,
            } = record;
            self.occurrences.push(PackageOccurrence {
                symbol: context.unit_symbol_id(&symbol, block.base)?,
                unit: unit.unit.clone(),
                range: text_range(range)?,
                target_source,
                target_revision: target_revision.map(|revision| context.target_revision(revision)),
                producer,
            });
        }
        for record in documents {
            self.documents.push(document(record, &block, context)?);
        }
        self.units.push(unit);
        Ok(())
    }

    fn counts(&self) -> PackageRecordCounts {
        PackageRecordCounts {
            units: count(self.units.len()),
            objects: count(self.objects.len()),
            declarations: count(self.declarations.len() + self.additional.len()),
            edges: count(self.edges.len()),
            occurrences: count(self.occurrences.len()),
            documents: count(self.documents.len()),
        }
    }

    fn publication(mut self, header: PackageRecordHeader) -> Result<PackagePublication, RiftError> {
        let PackageRecordHeader {
            analyzer_revision,
            target,
            library,
            namespace: owner,
            revision,

            artifact,
            documentation,
            warnings,
            counts: _,
            source_bytes: _,
        } = header;
        self.edges.sort_by(StoredEdge::stored_order);
        self.declarations.sort_by(|a, b| a.symbol.cmp(&b.symbol));
        if self
            .declarations
            .windows(2)
            .any(|pair| pair[0].symbol == pair[1].symbol)
        {
            return Err(invalid("duplicate first declaration ordinal"));
        }
        if !self.additional.is_empty() {
            self.additional
                .sort_by(|(a, left), (b, right)| (&left.symbol, a).cmp(&(&right.symbol, b)));
            for group in self.additional.chunk_by(|a, b| a.1.symbol == b.1.symbol) {
                if self
                    .declarations
                    .binary_search_by(|row| row.symbol.cmp(&group[0].1.symbol))
                    .is_err()
                    || group
                        .iter()
                        .enumerate()
                        .any(|(i, (ordinal, _))| u64::from(*ordinal) != count(i + 1))
                {
                    return Err(invalid("declaration ordinals are not consecutive"));
                }
            }
            // Stable sorting preserves the first declaration and the ordinal order of the rest.
            self.declarations
                .extend(self.additional.into_iter().map(|(_, row)| row));
            self.declarations.sort_by(|a, b| a.symbol.cmp(&b.symbol));
        }
        self.occurrences.sort_by(PackageOccurrence::stored_order);
        self.documents
            .sort_by(|left, right| (left.kind, &left.identity).cmp(&(right.kind, &right.identity)));
        Ok(PackagePublication {
            analyzer_revision,
            target,
            library,
            namespace: owner,
            revision,

            units: self.units,
            objects: self.objects,
            declarations: self.declarations,
            edges: self.edges,
            occurrences: self.occurrences,
            artifact,
            documents: self.documents,
            documentation,
            warnings,
        })
    }
}

fn declaration(
    record: PackageDeclarationRecord,
    block: &Block<'_>,
    context: &Context,
) -> Result<PackageSymbol, RiftError> {
    let PackageDeclarationRecord {
        ordinal: _,
        symbol,
        origin,
        range,
        syntax_element_kind,
        line,
        signature_indices,
        type_indices,
        documentation_indices,
        implementation_documentation,
        source,
        source_complete,
        public,
    } = record;
    let range = text_range(range)?;
    let source = match source {
        Some(source) => source,
        None if source_complete && block.unit.source_complete => {
            source_at(&block.unit.source, &range)
                .ok_or_else(|| invalid("declaration range is outside unit source"))?
                .to_owned()
        }
        None => return Err(invalid("declaration source is missing from a cut unit")),
    };
    let declaration = PackageSymbol {
        symbol: context.unit_symbol_id(&symbol, block.base)?,
        origin: origin.unwrap_or_else(|| block.origin.clone()),
        unit: block.unit.unit.clone(),
        range,
        syntax_element_kind,
        line,
        signature_indices,
        type_indices,
        documentation_indices,
        implementation_documentation,
        source,
        source_complete,
        public,
    };

    Ok(declaration)
}

fn document(
    record: PackageDocumentRecord,
    block: &Block<'_>,
    context: &Context,
) -> Result<PackageDocument, RiftError> {
    let PackageDocumentRecord {
        identity,
        kind,
        language,
        namespace: owner,

        name,
        qualified_name,
        identifier_terms,
        signature,
        documentation,
        declaration_source,
        file_content,
        file_content_from_unit,
    } = record;
    let unit = &block.unit.unit;
    let (identity, file_content) = match (kind, file_content_from_unit) {
        (PackageDocumentKind::Symbol, Some(UnitSourceContent)) => {
            return Err(invalid("symbol document takes its unit's source"));
        }
        (PackageDocumentKind::Symbol, None) => {
            let written = identity.ok_or_else(|| invalid("symbol document has no identity"))?;
            let symbol = UnitRecordSymbol::parse(written)
                .map_err(|_| invalid("symbol document identity is not a record symbol"))?;
            let symbol = context.unit_symbol_id(&symbol, block.base)?;
            (symbol.into_string(), file_content)
        }
        (PackageDocumentKind::File, from_unit) => {
            let identity = match identity {
                Some(identity) if identity == unit.to_string() => {
                    return Err(invalid("file document writes its unit identity"));
                }
                Some(identity) => identity,
                None => unit.to_string(),
            };
            let file_content = match (file_content, from_unit) {
                (Some(_), Some(UnitSourceContent)) => {
                    return Err(invalid("file document has two content values"));
                }
                (None, Some(UnitSourceContent)) => Some(block.unit.source.clone()),
                (stored, None) => stored,
            };
            (identity, file_content)
        }
    };
    let document = PackageDocument {
        identity,
        kind,
        unit: unit.clone(),
        language,
        namespace: owner,

        name,
        qualified_name,
        identifier_terms,
        signature,
        documentation,
        declaration_source,
        file_content,
    };

    Ok(document)
}
