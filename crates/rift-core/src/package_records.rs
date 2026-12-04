//! Writes a [`PackagePublication`] as a [`PackageRecordFile`] and reads it back.
//!
//! The artifact is RFC 8785 canonical JSON, so `header` precedes `records`: a reader checks
//! the format revision and the record counts before it decodes a record, then decodes one
//! unit block or object at a time. Each unit record carries one digest over its stored
//! content, its rows included, so unit records stay byte-identical across releases that do
//! not change them. The reader checks it, then computes each restored record's digest once.
//!
//! [`PackageRecordFile`]: rift_protocol::index::PackageRecordFile

use std::collections::{BTreeMap, BTreeSet};

use rift_error::{RiftError, errors};
use rift_protocol::canonical::canonical_json;
use rift_protocol::identity::{
    SymbolNamespace, parse_source_unit_identity, released_source_identity,
};
use rift_protocol::index::{
    NamespaceSymbolPath, PACKAGE_DOCUMENTS_CEILING, PACKAGE_PUBLICATION_FORMAT_REVISION,
    PACKAGE_SOURCE_BYTES_CEILING, PACKAGE_SYMBOLS_CEILING, PACKAGE_UNITS_CEILING,
    PackageDeclarationRecord, PackageDocument, PackageDocumentKind, PackageDocumentRecord,
    PackageEdgeRecord, PackageObjectRecord, PackageOccurrence, PackageOccurrenceRecord,
    PackagePublication, PackageRecordCounts, PackageRecordFile, PackageRecordHeader,
    PackageRecordLists, PackageSourceUnit, PackageSymbol, PackageUnitRecord, RecordRange,
    RecordSymbol, RecordTargetRevision, StoredEdge, UnitRecordSymbol, UnitSourceContent,
    UnitSymbolSuffix,
};
use rift_protocol::read::{
    Digest, PackageIdentity, RuntimeIdentity, SourceKind, SourceLocationKind, SourceUnitId,
    SourceUnitSpan, Symbol, SymbolFqdn, SymbolKind, SymbolOrigin, TextRange,
};
use rift_protocol::revision::Revision;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::FileDigest;

#[cfg(test)]
mod tests;

/// The digest of one publication record: its canonical JSON without the `digest` member,
/// in the wire form every publication digest takes.
///
/// # Errors
/// Returns the serializer's error if the record has no canonical JSON form.
pub fn record_digest<T: Serialize>(record: &T) -> Result<Digest, serde_json::Error> {
    let mut value = serde_json::to_value(record)?;
    if let Some(record) = value.as_object_mut() {
        record.remove("digest");
    }
    Ok(FileDigest::of(canonical_json(&value)?.as_bytes()).wire())
}

/// Writes `publication` as one canonical [`PackageRecordFile`] artifact.
///
/// The writer computes one digest per unit record.
///
/// [`PackageRecordFile`]: rift_protocol::index::PackageRecordFile
///
/// # Errors
/// Refuses another format revision, edges out of [`StoredEdge::stored_order`], a row that
/// names an absent source unit, a unit identity its path contradicts, or counts beyond
/// their bounds.
pub fn encode_package_publication(publication: &PackagePublication) -> Result<String, RiftError> {
    if publication.format_revision != PACKAGE_PUBLICATION_FORMAT_REVISION {
        return Err(invalid("publication record format revision differs"));
    }
    if !publication
        .edges
        .is_sorted_by(|left, right| left.stored_order(right).is_le())
    {
        return Err(invalid("publication edges are out of their stored order"));
    }
    let context = Context::new(&publication.namespace, &publication.revision)?;
    let mut blocks = UnitBlocks::new(publication, &context)?;
    for declaration in &publication.declarations {
        blocks.declaration(declaration, &context)?;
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
            format_revision: PACKAGE_PUBLICATION_FORMAT_REVISION,
            identity_format: publication.identity_format,
            analyzer_revision: publication.analyzer_revision.clone(),
            namespace: publication.namespace.clone(),
            revision: publication.revision.clone(),
            source_digest: publication.source_digest.clone(),
            artifact: publication.artifact.clone(),
            coverage: publication.coverage.clone(),
            documentation: publication.documentation.clone(),
            warnings: publication.warnings.clone(),
            counts,
            source_bytes: blocks.source_bytes,
        },
        records: PackageRecordLists {
            units: blocks.sealed()?,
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
/// [`StoredEdge::stored_order`], declarations in symbol, unit, and range order, occurrences
/// in unit, range, symbol, and producer order, and documents in kind and identity order.
///
/// [`PackageRecordFile`]: rift_protocol::index::PackageRecordFile
///
/// # Errors
/// Refuses another format revision, counts beyond their bounds or other than the records,
/// a unit record whose content has another digest, and a record whose symbol, unit, range,
/// or source the publication cannot restore.
pub fn decode_package_publication(bytes: &[u8]) -> Result<PackagePublication, RiftError> {
    if !bytes.starts_with(b"{\"header\":") {
        return Err(invalid("publication record format revision differs"));
    }
    let FrameInput { header, records } =
        serde_json::from_slice(bytes).map_err(|error| json_error(&error))?;
    if header.format_revision != PACKAGE_PUBLICATION_FORMAT_REVISION {
        return Err(invalid("publication record format revision differs"));
    }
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
    let publication = restored.publication(header);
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
        || counts.edges > rift_protocol::source::SOURCE_EDGES_MAX
        || counts.occurrences > rift_protocol::source::SOURCE_EDGES_MAX
    {
        return Err(invalid("publication record counts exceed their bounds"));
    }
    Ok(())
}

fn digest_of<T: Serialize>(record: &T) -> Result<Digest, RiftError> {
    record_digest(record).map_err(|error| json_error(&error))
}

/// Recomputes a stored record's digest and compares it with the one the record carries.
fn verify<T: Serialize>(record: &T, carried: &Digest) -> Result<(), RiftError> {
    if digest_of(record)? == *carried {
        Ok(())
    } else {
        Err(invalid("publication record digest differs"))
    }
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
            prefix: owner.symbol_prefix(),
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

    fn namespace_path(&self, id: &SymbolFqdn) -> Option<NamespaceSymbolPath> {
        let path = id.as_str().strip_prefix(&self.prefix)?;
        NamespaceSymbolPath::new(path.to_owned()).ok()
    }

    fn record_symbol(&self, id: &SymbolFqdn) -> RecordSymbol {
        self.namespace_path(id)
            .map_or_else(|| RecordSymbol::Full(id.clone()), RecordSymbol::Namespace)
    }

    fn unit_symbol(&self, id: &SymbolFqdn, base: Option<&SymbolFqdn>) -> UnitRecordSymbol {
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

    fn owned(&self, path: &NamespaceSymbolPath) -> Result<SymbolFqdn, RiftError> {
        SymbolFqdn::parse(&format!("{}{}", self.prefix, path.as_str()))
    }

    fn symbol(&self, symbol: &RecordSymbol) -> Result<SymbolFqdn, RiftError> {
        match symbol {
            RecordSymbol::Namespace(path) => self.owned(path),
            RecordSymbol::Full(id) => Ok(id.clone()),
        }
    }

    fn unit_symbol_id(
        &self,
        symbol: &UnitRecordSymbol,
        base: Option<&SymbolFqdn>,
    ) -> Result<SymbolFqdn, RiftError> {
        match symbol {
            UnitRecordSymbol::Unit(suffix) => {
                let base = base.ok_or_else(|| invalid("unit-relative symbol has no base"))?;
                SymbolFqdn::parse(&format!("{}{}", base.as_str(), suffix.as_str()))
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

fn add_source_bytes(total: u64, source: &str) -> Result<u64, RiftError> {
    let bytes = count(source.len());
    if bytes > u64::from(PACKAGE_SOURCE_BYTES_CEILING) {
        return Err(invalid("unit source byte count exceeds its bound"));
    }
    total
        .checked_add(bytes)
        .ok_or_else(|| invalid("publication source byte count exceeds its bound"))
}

fn validate_unit_path(id: &str, path: &str) -> Result<(), RiftError> {
    let (_, original) = parse_source_unit_identity(id)?;
    if path == original {
        Ok(())
    } else {
        Err(invalid("source unit path differs from its identity"))
    }
}

/// The unit blocks an encoder fills, with the context each block's rows share.
struct UnitBlocks {
    records: Vec<PackageUnitRecord>,
    by_unit: BTreeMap<String, usize>,
    bases: Vec<Option<SymbolFqdn>>,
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
            let PackageSourceUnit {
                unit: id,
                path,
                language,
                content_digest,
                source,
                source_complete,
                digest: _,
            } = unit;
            let derived = released_source_identity(&publication.namespace, &path.0)
                .is_ok_and(|derived| derived == id.0);
            if !derived {
                validate_unit_path(&id.0, &path.0)?;
            }
            if blocks.by_unit.insert(id.0.clone(), index).is_some() {
                return Err(invalid("publication repeats a source unit"));
            }
            blocks.source_bytes = add_source_bytes(blocks.source_bytes, source)?;
            let base = bases.get(id.0.as_str()).cloned();
            let origin = origins
                .get(id.0.as_str())
                .cloned()
                .flatten()
                .filter(|origin| *origin != context.origin);
            blocks.records.push(PackageUnitRecord {
                unit: (!derived).then(|| id.clone()),
                path: path.clone(),
                language: language.clone(),
                content_digest: content_digest.clone(),
                source: source.clone(),
                source_complete: *source_complete,
                base: base.as_ref().and_then(|base| context.namespace_path(base)),
                origin: origin.clone(),
                declarations: Vec::new(),
                edges: Vec::new(),
                occurrences: Vec::new(),
                documents: Vec::new(),
                digest: Digest(String::new()),
            });
            blocks.bases.push(base);
            blocks
                .origins
                .push(origin.unwrap_or_else(|| context.origin.clone()));
        }
        Ok(blocks)
    }

    /// The unit records, each with its digest.
    fn sealed(mut self) -> Result<Vec<PackageUnitRecord>, RiftError> {
        for record in &mut self.records {
            record.digest = record_digest(record).map_err(|error| json_error(&error))?;
        }
        Ok(self.records)
    }

    fn slot(&self, unit: &SourceUnitId) -> Result<usize, RiftError> {
        self.by_unit
            .get(unit.0.as_str())
            .copied()
            .ok_or_else(|| invalid("record source unit is absent"))
    }

    fn declaration(
        &mut self,
        declaration: &PackageSymbol,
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
            source,
            source_complete,
            public,
            digest: _,
        } = declaration;
        let index = self.slot(unit)?;
        let block = &self.records[index];
        let held = *source_complete
            && block.source_complete
            && source_at(&block.source, range) == Some(source.as_str());
        let record = PackageDeclarationRecord {
            symbol: context.unit_symbol(symbol, self.bases[index].as_ref()),
            origin: (*origin != self.origins[index]).then(|| origin.clone()),
            range: record_range(range)?,
            syntax_element_kind: syntax_element_kind.clone(),
            line: *line,
            signature_indices: signature_indices.clone(),
            type_indices: type_indices.clone(),
            documentation_indices: documentation_indices.clone(),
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
            target_facet,
            target_revision,
            producer,
        } = occurrence;
        let index = self.slot(unit)?;
        let record = PackageOccurrenceRecord {
            symbol: context.unit_symbol(symbol, self.bases[index].as_ref()),
            range: record_range(range)?,
            target_facet: target_facet.clone(),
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
            content_digest,
            name,
            qualified_name,
            identifier_terms,
            signature,
            documentation,
            declaration_source,
            file_content,
            digest: _,
        } = document;
        let index = self.slot(unit)?;
        let (identity, from_unit) = match kind {
            PackageDocumentKind::Symbol => {
                let symbol = SymbolFqdn::parse(identity)
                    .map_err(|_| invalid("symbol document identity is not a symbol"))?;
                let base = self.bases[index].as_ref();
                (Some(context.unit_symbol(&symbol, base).to_string()), false)
            }
            PackageDocumentKind::File => (
                (*identity != unit.0).then(|| identity.clone()),
                file_content.as_ref() == Some(&self.records[index].source),
            ),
        };
        self.records[index].documents.push(PackageDocumentRecord {
            identity,
            kind: *kind,
            language: language.clone(),
            namespace: owner.clone(),
            content_digest: content_digest.clone(),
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
) -> BTreeMap<&'publication str, SymbolFqdn> {
    let complete: BTreeMap<_, _> = publication
        .units
        .iter()
        .filter(|unit| unit.source_complete)
        .map(|unit| (unit.unit.0.as_str(), unit.source.len()))
        .collect();
    let modules: BTreeSet<_> = publication
        .objects
        .iter()
        .filter(|object| object.kinds.contains(&SymbolKind::Module))
        .filter_map(|object| object.fqdn.as_ref())
        .collect();
    let mut bases = BTreeMap::<&str, Option<&SymbolFqdn>>::new();
    for declaration in &publication.declarations {
        let unit = declaration.unit.0.as_str();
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
fn unit_origins(publication: &PackagePublication) -> BTreeMap<&str, Option<SymbolOrigin>> {
    let mut origins = BTreeMap::<&str, Option<SymbolOrigin>>::new();
    for declaration in &publication.declarations {
        origins
            .entry(declaration.unit.0.as_str())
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
    symbol: impl Fn(&SymbolFqdn) -> S,
) -> Result<PackageEdgeRecord<S>, RiftError> {
    let StoredEdge {
        from,
        kind,
        kinds,
        to,
        occurrence,
        target_facet,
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
        target_facet: target_facet.clone(),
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
    unit: Option<&SourceUnitId>,
    context: &Context,
    symbol: impl Fn(&S) -> Result<SymbolFqdn, RiftError>,
) -> Result<StoredEdge, RiftError> {
    let PackageEdgeRecord {
        from,
        kind,
        kinds,
        to,
        occurrence,
        target_facet,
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
        target_facet,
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
    edges: Vec<StoredEdge>,
    occurrences: Vec<PackageOccurrence>,
    documents: Vec<PackageDocument>,
    source_bytes: u64,
}

/// One decoded unit block's shared context.
struct Block<'block> {
    unit: &'block PackageSourceUnit,
    base: Option<&'block SymbolFqdn>,
    origin: &'block SymbolOrigin,
}

impl Restored {
    fn unit(
        &mut self,
        record: PackageUnitRecord,
        owner: &SymbolNamespace,
        context: &Context,
        units: &mut BTreeSet<String>,
    ) -> Result<(), RiftError> {
        verify(&record, &record.digest)?;
        let PackageUnitRecord {
            unit,
            path,
            language,
            content_digest,
            source,
            source_complete,
            base,
            origin,
            declarations,
            edges,
            occurrences,
            documents,
            digest: _,
        } = record;
        let derived = released_source_identity(owner, &path.0).ok();
        let id = match unit {
            Some(id) if derived.as_ref() == Some(&id.0) => {
                return Err(invalid("source unit writes the identity its path spells"));
            }
            Some(id) => {
                validate_unit_path(&id.0, &path.0)?;
                id
            }
            None => {
                SourceUnitId(derived.ok_or_else(|| invalid("source unit path spells no identity"))?)
            }
        };
        if !units.insert(id.0.clone()) {
            return Err(invalid("publication repeats a source unit"));
        }
        self.source_bytes = add_source_bytes(self.source_bytes, &source)?;
        let mut unit = PackageSourceUnit {
            unit: id,
            path,
            language,
            content_digest,
            source,
            source_complete,
            digest: Digest(String::new()),
        };
        unit.digest = digest_of(&unit)?;
        let base = base.map(|base| context.owned(&base)).transpose()?;
        let origin = origin.unwrap_or_else(|| context.origin.clone());
        let block = Block {
            unit: &unit,
            base: base.as_ref(),
            origin: &origin,
        };
        for record in declarations {
            self.declarations
                .push(declaration(record, &block, context)?);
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
                target_facet,
                target_revision,
                producer,
            } = record;
            self.occurrences.push(PackageOccurrence {
                symbol: context.unit_symbol_id(&symbol, block.base)?,
                unit: unit.unit.clone(),
                range: text_range(range)?,
                target_facet,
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
            declarations: count(self.declarations.len()),
            edges: count(self.edges.len()),
            occurrences: count(self.occurrences.len()),
            documents: count(self.documents.len()),
        }
    }

    fn publication(mut self, header: PackageRecordHeader) -> PackagePublication {
        let PackageRecordHeader {
            format_revision,
            identity_format,
            analyzer_revision,
            namespace: owner,
            revision,
            source_digest,
            artifact,
            coverage,
            documentation,
            warnings,
            counts: _,
            source_bytes: _,
        } = header;
        self.edges.sort_by(StoredEdge::stored_order);
        self.declarations.sort_by(|left, right| {
            (&left.symbol, &left.unit, left.range.start, left.range.end).cmp(&(
                &right.symbol,
                &right.unit,
                right.range.start,
                right.range.end,
            ))
        });
        self.occurrences.sort_by(PackageOccurrence::stored_order);
        self.documents
            .sort_by(|left, right| (left.kind, &left.identity).cmp(&(right.kind, &right.identity)));
        PackagePublication {
            format_revision,
            identity_format,
            analyzer_revision,
            namespace: owner,
            revision,
            source_digest,
            units: self.units,
            objects: self.objects,
            declarations: self.declarations,
            edges: self.edges,
            occurrences: self.occurrences,
            artifact,
            coverage,
            documents: self.documents,
            documentation,
            warnings,
        }
    }
}

fn declaration(
    record: PackageDeclarationRecord,
    block: &Block<'_>,
    context: &Context,
) -> Result<PackageSymbol, RiftError> {
    let PackageDeclarationRecord {
        symbol,
        origin,
        range,
        syntax_element_kind,
        line,
        signature_indices,
        type_indices,
        documentation_indices,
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
    let mut declaration = PackageSymbol {
        symbol: context.unit_symbol_id(&symbol, block.base)?,
        origin: origin.unwrap_or_else(|| block.origin.clone()),
        unit: block.unit.unit.clone(),
        range,
        syntax_element_kind,
        line,
        signature_indices,
        type_indices,
        documentation_indices,
        source,
        source_complete,
        public,
        digest: Digest(String::new()),
    };
    declaration.digest = digest_of(&declaration)?;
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
        content_digest,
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
                Some(identity) if identity == unit.0 => {
                    return Err(invalid("file document writes its unit identity"));
                }
                Some(identity) => identity,
                None => unit.0.clone(),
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
    let mut document = PackageDocument {
        identity,
        kind,
        unit: unit.clone(),
        language,
        namespace: owner,
        content_digest,
        name,
        qualified_name,
        identifier_terms,
        signature,
        documentation,
        declaration_source,
        file_content,
        digest: Digest(String::new()),
    };
    document.digest = digest_of(&document)?;
    Ok(document)
}
