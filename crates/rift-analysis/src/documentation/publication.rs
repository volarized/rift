//! Validates documentation metadata and computes complete replacement sets.

use std::collections::{BTreeMap, BTreeSet};

#[cfg(feature = "collector")]
use rift_protocol::documentation::DocumentationStage;
use rift_protocol::documentation::{
    DOCUMENTATION_BLOCKS_CEILING, DOCUMENTATION_HEADING_DEPTH_CEILING,
    DOCUMENTATION_REFERENCES_CEILING, DOCUMENTATION_SOURCES_CEILING,
    DOCUMENTATION_TEXT_BYTES_CEILING, DOCUMENTATION_TOTAL_BYTES_CEILING,
    DOCUMENTATION_WARNINGS_CEILING, DocumentationBlock, DocumentationBlockKind,
    DocumentationContentIdentity, DocumentationDigest, DocumentationIndex, DocumentationLink,
    DocumentationLinkResolution, DocumentationReference, DocumentationSource, DocumentationTarget,
    DocumentationWarning, DocumentationWarningKind,
};
use rift_protocol::read::{Digest, SymbolId, TextRange};

use super::identity::{is_digest, is_revision_digest};
use super::input::{source_selection_digest, validate_identity, validate_source_metadata};
use rift_error::{RiftError, errors};

/// Validates one read payload without requiring its remote revision to equal this build.
///
/// Callers compare the payload revision with their negotiated or captured publication.
///
/// # Errors
///
/// Refuses source, block, identity, range, digest, and count violations.
pub fn validate_documentation_hit(
    hit: &rift_protocol::documentation::DocumentationHit,
) -> Result<(), RiftError> {
    if !is_revision_digest(&hit.documentation_revision) || hit.block.source != hit.source.identity {
        return errors::analysis::documentation_identity_invalid()
            .field("documentation")
            .fail();
    }
    validate_source_metadata(&hit.source)?;
    validate_block(&hit.block, &hit.source, None)
}

/// Validates exact-symbol context, source facts, reference ordering, and total excerpt bytes.
///
/// # Errors
///
/// Refuses mismatched references, revisions, duplicate identities, and output bounds.
pub fn validate_documentation_context(
    context: &rift_protocol::documentation::DocumentationContext,
    symbol: &SymbolId,
) -> Result<(), RiftError> {
    use rift_protocol::documentation::{
        DOCUMENTATION_EXCERPT_BYTES_MAX, DOCUMENTATION_SYMBOL_REFERENCES_MAX,
    };
    if !is_revision_digest(&context.documentation_revision)
        || !valid_symbol_identity(symbol)
        || context.references.len() > DOCUMENTATION_SYMBOL_REFERENCES_MAX as usize
        || context.warnings.len() > DOCUMENTATION_WARNINGS_CEILING as usize
    {
        return errors::analysis::documentation_limit_exceeded()
            .field("documentation")
            .fail();
    }
    let mut identities = BTreeSet::new();
    let mut sources = BTreeMap::new();
    let mut previous = None;
    let mut excerpt_bytes = 0_usize;
    for hit in &context.references {
        validate_documentation_hit(&hit.documentation)?;
        let reference = &hit.reference;
        let block = &hit.documentation.block;
        let source = &hit.documentation.source;
        if reference.target != *symbol
            || reference.block != block.identity
            || block.symbol.is_some()
            || !is_digest(&reference.identity)
            || !identities.insert(&reference.identity)
            || !valid_text(&reference.authored, None)
            || !contains(&block.range, &reference.range)
            || hit.documentation.documentation_revision != context.documentation_revision
        {
            return errors::analysis::documentation_identity_invalid()
                .field("reference")
                .fail();
        }
        if let Some(prior) = sources.insert(&source.identity, source)
            && prior != source
        {
            return errors::analysis::documentation_identity_invalid()
                .field("source")
                .fail();
        }
        let order = (
            reference.evidence,
            &block.source,
            block.range.start,
            &block.identity,
            reference.range.start,
        );
        if previous.is_some_and(|prior| prior >= order) {
            return errors::analysis::documentation_order_invalid()
                .field("references")
                .fail();
        }
        previous = Some(order);
        let bytes = hit.excerpt.as_ref().map_or(0, String::len);
        excerpt_bytes = excerpt_bytes
            .checked_add(bytes)
            .filter(|total| *total <= DOCUMENTATION_EXCERPT_BYTES_MAX as usize)
            .ok_or_else(|| {
                errors::analysis::documentation_limit_exceeded()
                    .field("excerpt")
                    .error()
            })?;
        if bytes as u64 > block.range.end - block.range.start {
            return errors::analysis::documentation_range_invalid()
                .field("excerpt")
                .fail();
        }
    }
    // A bounded read may warn about the first reference outside its returned prefix.
    validate_warnings(&context.warnings, &sources, false)
}

/// A validated documentation index with exact-symbol reverse references.
#[derive(Debug)]
pub struct DocumentationCollection {
    #[cfg(feature = "collector")]
    limits: super::DocumentationLimits,
    index: DocumentationIndex,
    references: BTreeMap<SymbolId, Vec<usize>>,
    blocks: BTreeMap<DocumentationDigest, usize>,
    sources: BTreeMap<DocumentationContentIdentity, usize>,
    #[cfg(feature = "collector")]
    extraction_cache: Option<super::collect::ExtractionCache>,
    #[cfg(feature = "collector")]
    resolution_cache: Option<super::resolution::ResolutionCache>,
}

mod retained_size;

impl DocumentationCollection {
    /// Validates a bounded set of stored blocks and their source facts for search projection.
    ///
    /// The caller reads every record from one immutable publication set and checks its
    /// captured revision before this call. That revision can differ from this build.
    /// This view contains no links or reverse references;
    /// it does not replace the persisted complete collection or its selection digest.
    ///
    /// # Errors
    ///
    /// Refuses invalid revisions, duplicate identities, invalid ranges, or bounds.
    pub fn from_candidate_blocks(
        documentation_revision: Digest,
        mut sources: Vec<DocumentationSource>,
        mut blocks: Vec<DocumentationBlock>,
    ) -> Result<Self, RiftError> {
        if sources.len() > DOCUMENTATION_SOURCES_CEILING as usize
            || blocks.len() > DOCUMENTATION_BLOCKS_CEILING as usize
        {
            return errors::analysis::documentation_limit_exceeded()
                .field("projection.records")
                .fail();
        }
        sources.sort_by(|left, right| left.identity.cmp(&right.identity));
        blocks.sort_by(|left, right| {
            (&left.source, left.range.start, left.kind, &left.identity).cmp(&(
                &right.source,
                right.range.start,
                right.kind,
                &right.identity,
            ))
        });
        let selected = u32::try_from(sources.len()).map_err(|_| {
            errors::analysis::documentation_limit_exceeded()
                .field("sources")
                .error()
        })?;
        let selection_digest = source_selection_digest(sources.iter())?;
        let index = DocumentationIndex {
            documentation_revision,
            selection_digest,
            sources,
            blocks,
            links: Vec::new(),
            references: Vec::new(),
            unresolved_references: Vec::new(),
            coverage: rift_protocol::documentation::DocumentationCoverage {
                selected,
                parsed: selected,
                omitted: 0,
                truncated: 0,
                fields_omitted: rift_protocol::documentation::DocumentationFieldsOmitted::default(),
            },
            warnings: Vec::new(),
        };
        validate_counts(&index, None)?;
        Self::from_index(index, None)
    }

    /// Validates a complete candidate before its caller publishes it.
    ///
    /// The caller keeps its prior collection when this candidate is refused.
    /// Validation uses ordered lookups under source, block, and reference bounds.
    ///
    /// # Errors
    ///
    /// Returns a typed refusal for invalid identities, ranges, ordering, or edges.
    pub fn new(index: DocumentationIndex) -> Result<Self, RiftError> {
        Self::new_with_limits(index, None)
    }

    /// Validates a complete candidate under its accepted collection bounds.
    ///
    /// The candidate must use this build's documentation revision. `None` applies
    /// the protocol ceilings; supplied limits come from checked configuration.
    /// The caller keeps its prior collection when this candidate is refused.
    ///
    /// # Errors
    ///
    /// Refuses incompatible revisions, invalid identities, ranges, ordering,
    /// edges, or collection bounds.
    pub fn new_with_limits(
        index: DocumentationIndex,
        limits: Option<super::DocumentationLimits>,
    ) -> Result<Self, RiftError> {
        validate_counts(&index, limits.as_ref())?;
        if index.documentation_revision != super::documentation_revision() {
            return errors::analysis::documentation_revision_invalid()
                .field("documentation_revision")
                .fail();
        }
        Self::from_index(index, limits)
    }

    /// Validates a stored index under its accepted collection bounds, keeping its recorded
    /// documentation revision.
    ///
    /// A publication stored by an earlier build carries that build's documentation
    /// revision, which [`Self::new_with_limits`] refuses. This constructor serves the stored
    /// facts under the revision they were collected at and applies every other check
    /// `new_with_limits` applies.
    ///
    /// # Errors
    ///
    /// Refuses invalid identities, ranges, ordering, edges, or collection bounds.
    pub fn from_stored(
        index: DocumentationIndex,
        limits: Option<super::DocumentationLimits>,
    ) -> Result<Self, RiftError> {
        validate_counts(&index, limits.as_ref())?;
        Self::from_index(index, limits)
    }

    fn from_index(
        index: DocumentationIndex,
        limits: Option<super::DocumentationLimits>,
    ) -> Result<Self, RiftError> {
        let sources = validate_sources(&index)?;
        let selection_digest = source_selection_digest(index.sources.iter())?;
        if index.selection_digest != selection_digest {
            return errors::analysis::documentation_digest_mismatch()
                .field("selection_digest")
                .fail();
        }
        let blocks = validate_blocks(&index, &sources, limits.as_ref())?;
        validate_links(&index, &sources, &blocks, limits.as_ref())?;
        validate_warnings(&index.warnings, &sources, true)?;
        let mut references = validate_references(&index, &blocks, limits.as_ref())?;
        for positions in references.values_mut() {
            positions.sort_by_key(|position| {
                let reference = &index.references[*position];
                let block = blocks[&reference.block];
                (
                    reference.evidence,
                    &block.source,
                    block.range.start,
                    &block.identity,
                    reference.range.start,
                )
            });
        }
        let blocks = index
            .blocks
            .iter()
            .enumerate()
            .map(|(position, block)| (block.identity.clone(), position))
            .collect();
        let sources = index
            .sources
            .iter()
            .enumerate()
            .map(|(position, source)| (source.identity.clone(), position))
            .collect();
        Ok(Self {
            #[cfg(feature = "collector")]
            limits: limits.unwrap_or_default(),
            index,
            references,
            blocks,
            sources,
            #[cfg(feature = "collector")]
            extraction_cache: None,
            #[cfg(feature = "collector")]
            resolution_cache: None,
        })
    }

    #[cfg(feature = "collector")]
    pub(super) fn with_extraction_cache(mut self, cache: super::collect::ExtractionCache) -> Self {
        self.extraction_cache = Some(cache);
        self
    }

    #[cfg(feature = "collector")]
    pub(super) fn extraction_cache(&self) -> Option<&super::collect::ExtractionCache> {
        self.extraction_cache.as_ref()
    }

    #[cfg(feature = "collector")]
    pub(super) fn resolution_cache(&self) -> Option<&super::resolution::ResolutionCache> {
        self.resolution_cache.as_ref()
    }

    /// Reopens validated source inputs for the same bytes, syntax, and partition bounds.
    /// Selection, cumulative bounds, and declaration resolution still use this build's inputs.
    #[cfg(feature = "collector")]
    #[must_use]
    pub fn reuse_source_input<'source>(
        &self,
        identity: &DocumentationContentIdentity,
        text: &'source std::sync::Arc<String>,
        syntax: Option<&std::sync::Arc<rift_syntax::SyntaxFacts>>,
        format: rift_protocol::documentation::DocumentationSourceFormat,
        chunk_bytes: usize,
        limits: super::DocumentationLimits,
    ) -> Option<super::DocumentationInput<'source>> {
        self.extraction_cache()?
            .sources
            .get(identity)?
            .prepared
            .as_ref()?
            .reuse(
                self.source(identity)?,
                text,
                syntax,
                format,
                chunk_bytes,
                limits,
            )
    }

    /// Looks up every declaration answer that can affect this complete collection.
    ///
    /// The returned proof applies while the selected sources, extraction inputs, and
    /// collection limits are unchanged. Without a complete dependency cache, the
    /// caller must resolve the collection again.
    #[cfg(feature = "collector")]
    #[must_use]
    pub fn declaration_dependencies(
        &self,
    ) -> Option<super::DocumentationDeclarationDependencies<'_>> {
        self.resolution_cache()?.declaration_dependencies()
    }

    #[cfg(feature = "collector")]
    pub(super) fn with_resolution_cache(
        mut self,
        cache: Option<super::resolution::ResolutionCache>,
    ) -> Self {
        self.resolution_cache = cache;
        self
    }

    #[cfg(feature = "collector")]
    /// Appends source warnings and omissions, then validates complete publication.
    ///
    /// # Errors
    ///
    /// Refuses omission counts outside the documentation source bound or invalid metadata.
    pub fn with_source_omissions(
        self,
        omissions: Vec<(DocumentationContentIdentity, DocumentationWarningKind)>,
    ) -> Result<Self, RiftError> {
        if omissions.len() > self.limits.sources_max as usize {
            return errors::analysis::documentation_limit_exceeded()
                .field("sources")
                .fail();
        }
        let omitted_count = u32::try_from(omissions.len()).map_err(|_| {
            errors::analysis::documentation_limit_exceeded()
                .field("sources")
                .error()
        })?;
        let DocumentationCollection {
            mut index,
            limits,
            #[cfg(feature = "collector")]
            extraction_cache,
            #[cfg(feature = "collector")]
            resolution_cache,
            ..
        } = self;
        index.coverage.selected = index
            .coverage
            .selected
            .checked_add(omitted_count)
            .filter(|count| *count <= limits.sources_max)
            .ok_or_else(|| {
                errors::analysis::documentation_limit_exceeded()
                    .field("sources")
                    .error()
            })?;
        index.coverage.omitted = index
            .coverage
            .omitted
            .checked_add(omitted_count)
            .ok_or_else(|| {
                errors::analysis::documentation_limit_exceeded()
                    .field("sources")
                    .error()
            })?;
        let warning_slots = (limits.warnings_max as usize).saturating_sub(index.warnings.len());
        for (source, kind) in omissions.into_iter().take(warning_slots) {
            index.warnings.push(DocumentationWarning {
                source,
                stage: DocumentationStage::Source,
                kind,
                count: 1,
            });
        }
        let mut collection = Self::new_with_limits(index, Some(limits))?;
        #[cfg(feature = "collector")]
        {
            collection.extraction_cache = extraction_cache;
            collection.resolution_cache = resolution_cache;
        }
        Ok(collection)
    }

    /// Returns the complete metadata publication.
    #[must_use]
    pub const fn index(&self) -> &DocumentationIndex {
        &self.index
    }

    /// Looks up one block by its exact identity.
    #[must_use]
    pub fn block(&self, identity: &DocumentationDigest) -> Option<&DocumentationBlock> {
        self.blocks
            .get(identity)
            .map(|position| &self.index.blocks[*position])
    }

    /// Looks up one content owner's source facts.
    #[must_use]
    pub fn source(&self, identity: &DocumentationContentIdentity) -> Option<&DocumentationSource> {
        self.sources
            .get(identity)
            .map(|position| &self.index.sources[*position])
    }

    /// Takes the complete metadata publication for persistence.
    #[must_use]
    pub fn into_index(self) -> DocumentationIndex {
        self.index
    }

    /// Returns references to one exact declaration without repeating name matching.
    pub fn references_to<'collection>(
        &'collection self,
        symbol: &SymbolId,
    ) -> impl Iterator<Item = &'collection DocumentationReference> {
        self.references
            .get(symbol)
            .into_iter()
            .flatten()
            .map(|position| &self.index.references[*position])
    }

    /// Computes block and reference changes against a previous complete collection.
    #[must_use]
    pub fn changes_from(&self, previous: Option<&Self>) -> DocumentationChanges {
        let blocks: BTreeMap<_, _> = self
            .index
            .blocks
            .iter()
            .map(|block| (&block.identity, block))
            .collect();
        let references: BTreeMap<_, _> = self
            .index
            .references
            .iter()
            .map(|reference| (&reference.identity, reference))
            .collect();
        let prior_blocks = previous
            .map(|prior| {
                prior
                    .index
                    .blocks
                    .iter()
                    .map(|block| (&block.identity, block))
                    .collect()
            })
            .unwrap_or_default();
        let prior_references = previous
            .map(|prior| {
                prior
                    .index
                    .references
                    .iter()
                    .map(|reference| (&reference.identity, reference))
                    .collect()
            })
            .unwrap_or_default();
        DocumentationChanges {
            sources: source_changes(
                &self.index.sources,
                previous.map(|p| p.index.sources.as_slice()),
            ),
            blocks: keyed_changes(&blocks, &prior_blocks),
            links: link_changes(
                &self.index.links,
                previous.map(|p| p.index.links.as_slice()),
            ),
            references: keyed_changes(&references, &prior_references),
        }
    }
}

/// Keys added, replaced, or removed between a current keyed set and a prior one.
#[derive(Debug, PartialEq, Eq)]
pub struct KeyedChanges<K> {
    /// Keys only the current set holds.
    pub added: Vec<K>,
    /// Keys both sets hold under unequal values.
    pub replaced: Vec<K>,
    /// Keys only the prior set holds.
    pub removed: Vec<K>,
}

impl<K> Default for KeyedChanges<K> {
    fn default() -> Self {
        Self {
            added: Vec::new(),
            replaced: Vec::new(),
            removed: Vec::new(),
        }
    }
}

impl<K> KeyedChanges<K> {
    /// Whether the two sets held the same keys under equal values.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.replaced.is_empty() && self.removed.is_empty()
    }
}

/// Added, replaced, and removed identities for one metadata record family.
pub type DocumentationRecordChanges = KeyedChanges<DocumentationDigest>;

/// Source identities added, replaced, or removed by one collection.
pub type DocumentationSourceChanges = KeyedChanges<DocumentationContentIdentity>;

/// Compares a current keyed set with a prior one, in key order.
///
/// A key only the current set holds is added, one both hold under unequal values is
/// replaced, and one only the prior set holds is removed. Work is one lookup per key of
/// either set. Every documentation record family, and a store comparing what it recorded
/// with what it is about to write, answers through this one comparison.
#[must_use]
pub fn keyed_changes<K: Ord + Clone, T: PartialEq>(
    current: &BTreeMap<&K, &T>,
    previous: &BTreeMap<&K, &T>,
) -> KeyedChanges<K> {
    let mut changes = KeyedChanges::default();
    for (key, value) in current {
        match previous.get(key) {
            None => changes.added.push((*key).clone()),
            Some(before) if before != value => changes.replaced.push((*key).clone()),
            Some(_) => {}
        }
    }
    changes.removed = previous
        .keys()
        .filter(|key| !current.contains_key(*key))
        .map(|key| (*key).clone())
        .collect();
    changes
}

/// Authored links added, replaced, or removed by one collection.
#[derive(Debug, Default, PartialEq)]
pub struct DocumentationLinkChanges {
    /// Links absent from the prior collection.
    pub added: Vec<DocumentationLink>,
    /// Links at the same block range whose destination or resolution changed.
    pub replaced: Vec<DocumentationLinkReplacement>,
    /// Prior links absent from the current collection.
    pub removed: Vec<DocumentationLink>,
}

/// Previous and current links at one stable block range.
#[derive(Debug, PartialEq)]
pub struct DocumentationLinkReplacement {
    /// Prior link record.
    pub previous: DocumentationLink,
    /// Current link record.
    pub current: DocumentationLink,
}

/// Complete changes computed before documentation publication.
#[derive(Debug, PartialEq)]
pub struct DocumentationChanges {
    /// Changes to selected source owners.
    pub sources: DocumentationSourceChanges,
    /// Changes to addressed prose and code blocks.
    pub blocks: DocumentationRecordChanges,
    /// Changes to authored destinations and their resolutions.
    pub links: DocumentationLinkChanges,
    /// Changes to exact declaration references.
    pub references: DocumentationRecordChanges,
}

fn source_changes(
    current: &[DocumentationSource],
    previous: Option<&[DocumentationSource]>,
) -> DocumentationSourceChanges {
    let current: BTreeMap<_, _> = current
        .iter()
        .map(|source| (&source.identity, source))
        .collect();
    let previous: BTreeMap<_, _> = previous
        .into_iter()
        .flatten()
        .map(|source| (&source.identity, source))
        .collect();
    keyed_changes(&current, &previous)
}

type LinkAddress = (DocumentationDigest, u64, u64);

fn link_changes(
    current: &[DocumentationLink],
    previous: Option<&[DocumentationLink]>,
) -> DocumentationLinkChanges {
    let current: BTreeMap<_, _> = current
        .iter()
        .map(|link| (link_address(link), link))
        .collect();
    let previous: BTreeMap<_, _> = previous
        .into_iter()
        .flatten()
        .map(|link| (link_address(link), link))
        .collect();
    let mut changes = DocumentationLinkChanges::default();
    for (address, link) in &current {
        match previous.get(address) {
            None => changes.added.push((*link).clone()),
            Some(before) if before != link => {
                changes.replaced.push(DocumentationLinkReplacement {
                    previous: (*before).clone(),
                    current: (*link).clone(),
                });
            }
            Some(_) => {}
        }
    }
    changes.removed = previous
        .iter()
        .filter(|(address, _)| !current.contains_key(address))
        .map(|(_, link)| (*link).clone())
        .collect();
    changes
}

fn link_address(link: &DocumentationLink) -> LinkAddress {
    (link.block.clone(), link.range.start, link.range.end)
}

fn validate_counts(
    index: &DocumentationIndex,
    limits: Option<&super::DocumentationLimits>,
) -> Result<(), RiftError> {
    let counts = [
        (
            "sources",
            index.sources.len(),
            limits.map_or(DOCUMENTATION_SOURCES_CEILING, |limits| limits.sources_max),
        ),
        (
            "blocks",
            index.blocks.len(),
            limits.map_or(DOCUMENTATION_BLOCKS_CEILING, |limits| limits.blocks_max),
        ),
        (
            "links",
            index.links.len(),
            limits.map_or(DOCUMENTATION_REFERENCES_CEILING, |limits| {
                limits.references_max
            }),
        ),
        (
            "references",
            index.references.len(),
            limits.map_or(DOCUMENTATION_REFERENCES_CEILING, |limits| {
                limits.references_max
            }),
        ),
        (
            "unresolved_references",
            index.unresolved_references.len(),
            limits.map_or(DOCUMENTATION_REFERENCES_CEILING, |limits| {
                limits.references_max
            }),
        ),
        (
            "warnings",
            index.warnings.len(),
            limits.map_or(DOCUMENTATION_WARNINGS_CEILING, |limits| limits.warnings_max),
        ),
    ];
    if let Some((field, _, _)) = counts
        .into_iter()
        .find(|(_, count, bound)| *count > *bound as usize)
    {
        return errors::analysis::documentation_limit_exceeded()
            .field(field)
            .fail();
    }
    if !is_revision_digest(&index.documentation_revision) {
        return errors::analysis::documentation_revision_invalid()
            .field("documentation_revision")
            .fail();
    }
    if !is_digest(&index.selection_digest) {
        return errors::analysis::documentation_digest_mismatch()
            .field("selection_digest")
            .fail();
    }
    let accounted = index.coverage.parsed.checked_add(index.coverage.omitted);
    let counts_match = accounted == Some(index.coverage.selected);
    let truncation_bounded = index.coverage.truncated <= index.coverage.parsed;
    // Acquisition can omit a source before a complete source record exists. Those
    // sources still count as selected and omitted and carry a source warning.
    let retained = u32::try_from(index.sources.len()).unwrap_or(u32::MAX);
    let selected_matches = retained >= index.coverage.parsed
        && retained <= index.coverage.selected
        && index.coverage.selected
            <= limits.map_or(DOCUMENTATION_SOURCES_CEILING, |limits| limits.sources_max);
    if !counts_match || !truncation_bounded || !selected_matches {
        return errors::analysis::documentation_limit_exceeded()
            .field("coverage")
            .fail();
    }
    Ok(())
}

fn validate_sources(
    index: &DocumentationIndex,
) -> Result<BTreeMap<&DocumentationContentIdentity, &DocumentationSource>, RiftError> {
    let mut sources = BTreeMap::new();
    let mut previous = None;
    let mut total_bytes = 0_u64;
    for source in &index.sources {
        validate_source_metadata(source)?;
        if previous.is_some_and(|identity| identity >= &source.identity) {
            return errors::analysis::documentation_order_invalid()
                .field("sources")
                .fail();
        }
        total_bytes = total_bytes
            .checked_add(source.byte_length)
            .filter(|bytes| *bytes <= DOCUMENTATION_TOTAL_BYTES_CEILING)
            .ok_or_else(|| {
                errors::analysis::documentation_limit_exceeded()
                    .field("source_bytes")
                    .error()
            })?;
        previous = Some(&source.identity);
        sources.insert(&source.identity, source);
    }
    Ok(sources)
}

fn validate_blocks<'index>(
    index: &'index DocumentationIndex,
    sources: &BTreeMap<&DocumentationContentIdentity, &DocumentationSource>,
    limits: Option<&super::DocumentationLimits>,
) -> Result<BTreeMap<&'index DocumentationDigest, &'index DocumentationBlock>, RiftError> {
    let mut blocks = BTreeMap::new();
    let mut previous = None;
    for block in &index.blocks {
        let source = sources.get(&block.source).ok_or_else(|| {
            errors::analysis::documentation_target_missing()
                .field("block.source")
                .error()
        })?;
        validate_block(block, source, limits)?;
        let order = (
            &block.source,
            block.range.start,
            block.kind,
            &block.identity,
        );
        if previous.is_some_and(|prior| prior >= order) {
            return errors::analysis::documentation_order_invalid()
                .field("blocks")
                .fail();
        }
        if blocks.insert(&block.identity, block).is_some() {
            return errors::analysis::documentation_identity_invalid()
                .field("block.identity")
                .fail();
        }
        previous = Some(order);
    }
    Ok(blocks)
}

fn validate_block(
    block: &DocumentationBlock,
    source: &DocumentationSource,
    limits: Option<&super::DocumentationLimits>,
) -> Result<(), RiftError> {
    let range_valid = block.range.end > block.range.start && block.range.end <= source.byte_length;
    let line_valid = block.line > 0 && block.line <= source.byte_length;
    if !range_valid || !line_valid {
        return errors::analysis::documentation_range_invalid()
            .field("block.range")
            .fail();
    }
    if !is_digest(&block.identity) || !is_digest(&block.content_digest) {
        return errors::analysis::documentation_digest_mismatch()
            .field("block.identity")
            .fail();
    }
    let symbol_valid = block.symbol.as_ref().is_none_or(valid_symbol_identity);
    let attached_comment_matches = (source.format
        == rift_protocol::documentation::DocumentationSourceFormat::AttachedComment)
        == block.symbol.is_some();
    let language_valid = block
        .language
        .as_ref()
        .is_none_or(|language| valid_text(language, limits));
    let prose_valid = block.kind != DocumentationBlockKind::Prose || block.language.is_none();
    if !symbol_valid {
        return errors::analysis::documentation_identity_invalid()
            .field("block.symbol")
            .fail();
    }
    if !attached_comment_matches || !language_valid || !prose_valid {
        return errors::analysis::documentation_format_invalid()
            .field("block.language")
            .fail();
    }
    validate_headings(block, limits)?;
    validate_chunks(block, source)
}

pub(super) fn valid_text(text: &str, limits: Option<&super::DocumentationLimits>) -> bool {
    !text.is_empty() && text_fits(text, limits)
}

fn valid_symbol_identity(symbol: &SymbolId) -> bool {
    SymbolId::parse(&symbol.0).is_ok() || rift_core::parse_symbol_identity(&symbol.0).is_ok()
}

fn validate_headings(
    block: &DocumentationBlock,
    limits: Option<&super::DocumentationLimits>,
) -> Result<(), RiftError> {
    let maximum = limits.map_or(DOCUMENTATION_HEADING_DEPTH_CEILING, |limits| {
        limits.heading_depth_max
    });
    if block.heading_path.len() > maximum as usize {
        return errors::analysis::documentation_limit_exceeded()
            .field("heading_path")
            .fail();
    }
    let mut previous_level = 0;
    for heading in &block.heading_path {
        let ordered = heading.level > previous_level && heading.level <= maximum;
        if !ordered || !valid_text(&heading.name, limits) {
            return errors::analysis::documentation_order_invalid()
                .field("heading_path")
                .fail();
        }
        previous_level = heading.level;
    }
    Ok(())
}

fn validate_chunks(
    block: &DocumentationBlock,
    source: &DocumentationSource,
) -> Result<(), RiftError> {
    if block.chunks.len() > DOCUMENTATION_BLOCKS_CEILING as usize {
        return errors::analysis::documentation_limit_exceeded()
            .field("chunks")
            .fail();
    }
    let mut identities = BTreeSet::new();
    let mut previous_start = 0;
    for chunk in &block.chunks {
        let valid_identity = rift_ranking::DocumentIdentity::new(&chunk.identity).is_ok()
            && identities.insert(&chunk.identity);
        let ordered = chunk.range.start >= previous_start;
        let valid_range =
            chunk.range.end > chunk.range.start && chunk.range.end <= source.byte_length;
        let intersects = chunk.range.start < block.range.end && block.range.start < chunk.range.end;
        if !valid_identity || !ordered || !valid_range || !intersects {
            return errors::analysis::documentation_range_invalid()
                .field("chunks")
                .fail();
        }
        previous_start = chunk.range.start;
    }
    Ok(())
}

/// Whether `text` fits the accepted text bound.
pub(super) fn text_fits(text: &str, limits: Option<&super::DocumentationLimits>) -> bool {
    text.len() as u64
        <= limits.map_or(u64::from(DOCUMENTATION_TEXT_BYTES_CEILING), |limits| {
            limits.text_bytes_max
        })
}

pub(super) fn contains(outer: &TextRange, inner: &TextRange) -> bool {
    outer.start <= inner.start && inner.start < inner.end && inner.end <= outer.end
}

pub(super) fn contains_link_range(block: &TextRange, range: &TextRange) -> bool {
    if range.start == range.end {
        block.start <= range.start && range.start <= block.end
    } else {
        contains(block, range)
    }
}

fn validate_links(
    index: &DocumentationIndex,
    sources: &BTreeMap<&DocumentationContentIdentity, &DocumentationSource>,
    blocks: &BTreeMap<&DocumentationDigest, &DocumentationBlock>,
    limits: Option<&super::DocumentationLimits>,
) -> Result<(), RiftError> {
    let mut addresses = BTreeSet::new();
    for link in &index.links {
        let block = blocks.get(&link.block).ok_or_else(|| {
            errors::analysis::documentation_target_missing()
                .field("link.block")
                .error()
        })?;
        if !addresses.insert(link_address(link)) {
            return errors::analysis::documentation_identity_invalid()
                .field("link")
                .fail();
        }
        if !contains_link_range(&block.range, &link.range) {
            return errors::analysis::documentation_range_invalid()
                .field("link")
                .fail();
        }
        if !text_fits(&link.authored, limits) {
            return errors::analysis::documentation_limit_exceeded()
                .field("link")
                .fail();
        }
        if let DocumentationLinkResolution::Resolved { target } = &link.resolution {
            validate_link_target(target, sources, blocks)?;
        }
    }
    Ok(())
}

fn validate_link_target(
    target: &DocumentationTarget,
    sources: &BTreeMap<&DocumentationContentIdentity, &DocumentationSource>,
    blocks: &BTreeMap<&DocumentationDigest, &DocumentationBlock>,
) -> Result<(), RiftError> {
    match target {
        DocumentationTarget::Block { identity } => {
            if blocks.contains_key(identity) {
                Ok(())
            } else {
                errors::analysis::documentation_target_missing()
                    .field("link.target.block")
                    .fail()
            }
        }
        DocumentationTarget::Source { source, range } => {
            let target = sources.get(source).ok_or_else(|| {
                errors::analysis::documentation_target_missing()
                    .field("link.target.source")
                    .error()
            })?;
            let empty_source_range = target.byte_length == 0 && range.start == 0 && range.end == 0;
            let valid_range = range.start <= range.end
                && range.end <= target.byte_length
                && (range.start < range.end || empty_source_range);
            if valid_range {
                Ok(())
            } else {
                errors::analysis::documentation_range_invalid()
                    .field("link.target.range")
                    .fail()
            }
        }
        DocumentationTarget::Symbol { symbol } => {
            if valid_symbol_identity(symbol) {
                Ok(())
            } else {
                errors::analysis::documentation_identity_invalid()
                    .field("link.target.symbol")
                    .fail()
            }
        }
    }
}

fn validate_warnings(
    warnings: &[DocumentationWarning],
    sources: &BTreeMap<&DocumentationContentIdentity, &DocumentationSource>,
    complete: bool,
) -> Result<(), RiftError> {
    let mut prior = Vec::new();
    for warning in warnings {
        validate_identity(&warning.source)?;
        if warning.count == 0 {
            return errors::analysis::documentation_range_invalid()
                .field("warning.count")
                .fail();
        }
        let key = (&warning.source, warning.stage, warning.kind);
        if prior.contains(&key) {
            return errors::analysis::documentation_identity_invalid()
                .field("warning")
                .fail();
        }
        prior.push(key);
        let may_name_omitted_source = matches!(
            warning.kind,
            DocumentationWarningKind::SourceUnavailable
                | DocumentationWarningKind::UnsupportedFormat
                | DocumentationWarningKind::MalformedSource
        );
        if complete && !sources.contains_key(&warning.source) && !may_name_omitted_source {
            return errors::analysis::documentation_target_missing()
                .field("warning.source")
                .fail();
        }
    }
    Ok(())
}

fn validate_references(
    index: &DocumentationIndex,
    blocks: &BTreeMap<&DocumentationDigest, &DocumentationBlock>,
    limits: Option<&super::DocumentationLimits>,
) -> Result<BTreeMap<SymbolId, Vec<usize>>, RiftError> {
    let mut identities = BTreeSet::new();
    let mut reverse: BTreeMap<SymbolId, Vec<usize>> = BTreeMap::new();
    let mut previous = None;
    for (position, reference) in index.references.iter().enumerate() {
        let block = blocks.get(&reference.block).ok_or_else(|| {
            errors::analysis::documentation_target_missing()
                .field("reference.block")
                .error()
        })?;
        let unique = identities.insert(&reference.identity);
        let symbol_valid = valid_symbol_identity(&reference.target);
        if !unique
            || !symbol_valid
            || !valid_text(&reference.authored, limits)
            || !is_digest(&reference.identity)
        {
            return errors::analysis::documentation_identity_invalid()
                .field("reference.identity")
                .fail();
        }
        if !contains(&block.range, &reference.range) || block.symbol.is_some() {
            return errors::analysis::documentation_range_invalid()
                .field("reference.range")
                .fail();
        }
        let order = (
            reference.evidence,
            &reference.block,
            reference.range.start,
            &reference.identity,
        );
        if previous.is_some_and(|prior| prior >= order) {
            return errors::analysis::documentation_order_invalid()
                .field("references")
                .fail();
        }
        previous = Some(order);
        reverse
            .entry(reference.target.clone())
            .or_default()
            .push(position);
    }
    for candidate in &index.unresolved_references {
        let block = blocks.get(&candidate.block).ok_or_else(|| {
            errors::analysis::documentation_target_missing()
                .field("reference.block")
                .error()
        })?;
        let language_valid = candidate.language.as_ref().is_none_or(|language| {
            rift_protocol::read::Language::from_identity_segment(&language.identity_segment())
                .is_ok()
        });
        if !contains(&block.range, &candidate.range)
            || !valid_text(&candidate.authored, limits)
            || !language_valid
        {
            return errors::analysis::documentation_range_invalid()
                .field("reference.range")
                .fail();
        }
    }
    Ok(reverse)
}

#[cfg(test)]
mod tests {
    use rift_protocol::documentation::{
        DocumentationBlock, DocumentationBlockKind, DocumentationContentIdentity,
        DocumentationCoverage, DocumentationIndex, DocumentationLink, DocumentationLinkResolution,
        DocumentationReference, DocumentationReferenceCandidate, DocumentationReferenceEvidence,
        DocumentationSelectionReason, DocumentationSource, DocumentationSourceFormat,
        DocumentationSourceIdentity, DocumentationTarget, DocumentationUnresolvedReason,
    };
    use rift_protocol::read::{
        Digest, ProjectPath, SourceKind, SourceLocationKind, SymbolId, SymbolOrigin, TextRange,
    };

    use crate::documentation::{content_digest, documentation_revision};

    use super::DocumentationCollection;
    use crate::documentation::DocumentationViolation;

    fn reference_collection(text: &str) -> (DocumentationCollection, SymbolId) {
        let mut candidate = index(vec![source("README.md", text)]);
        candidate.blocks[0].range.end = text.len() as u64;
        let symbol = SymbolId(rift_core::symbol_identity("rust", "src/lib.rs", "Thing"));
        for start in [0, 6] {
            candidate.references.push(DocumentationReference {
                identity: content_digest(&[u8::try_from(start).expect("fixture reference offset")]),
                block: candidate.blocks[0].identity.clone(),
                target: symbol.clone(),
                range: TextRange {
                    start,
                    end: start + 5,
                },
                authored: "Thing".to_owned(),
                evidence: DocumentationReferenceEvidence::UniqueName,
            });
        }
        (
            DocumentationCollection::new(candidate).expect("valid references"),
            symbol,
        )
    }

    fn assert_refusal(
        error: &rift_error::RiftError,
        violation: DocumentationViolation,
        field: &str,
    ) {
        assert_eq!(crate::documentation::failure::violation(error), violation);
        assert_eq!(
            crate::documentation::failure::context_value(error, "field").as_deref(),
            Some(field)
        );
        assert!(std::error::Error::source(error).is_none());
    }

    #[test]
    fn context_refuses_mismatched_reference_facts_and_source_metadata() {
        let text = "Thing Thing";
        let (collection, symbol) = reference_collection(text);
        let context =
            crate::documentation::documentation_context(&collection, &symbol, |_| Some(text));
        super::validate_documentation_context(&context, &symbol).expect("valid context");

        let mut wrong_target = context.clone();
        wrong_target.references[0].reference.target =
            SymbolId(rift_core::symbol_identity("rust", "src/lib.rs", "Other"));
        let mut wrong_block = context.clone();
        wrong_block.references[0].reference.block = content_digest(b"other block");
        let mut wrong_revision = context.clone();
        wrong_revision.references[0]
            .documentation
            .documentation_revision = Digest("0".repeat(rift_core::constants::DIGEST_WIRE_CHARS));
        let mut repeated_identity = context.clone();
        repeated_identity.references[1].reference.identity =
            repeated_identity.references[0].reference.identity.clone();
        let mut outside_block = context.clone();
        outside_block.references[0].reference.range.end = text.len() as u64 + 1;
        for refused in [
            wrong_target,
            wrong_block,
            wrong_revision,
            repeated_identity,
            outside_block,
        ] {
            let error = super::validate_documentation_context(&refused, &symbol)
                .expect_err("mismatched reference");
            assert_refusal(&error, DocumentationViolation::Identity, "reference");
        }

        let mut inconsistent_source = context.clone();
        inconsistent_source.references[1]
            .documentation
            .source
            .revision = content_digest(b"another tree");
        let error = super::validate_documentation_context(&inconsistent_source, &symbol)
            .expect_err("different metadata for one source");
        assert_refusal(&error, DocumentationViolation::Identity, "source");

        let mut reversed = context;
        reversed.references.reverse();
        let error = super::validate_documentation_context(&reversed, &symbol)
            .expect_err("references out of order");
        assert_refusal(&error, DocumentationViolation::Order, "references");
    }

    #[test]
    fn context_refuses_invalid_revision_symbol_and_reference_count() {
        let (collection, symbol) = reference_collection("Thing Thing");
        let context = crate::documentation::documentation_context(&collection, &symbol, |_| None);
        let mut bad_revision = context.clone();
        bad_revision.documentation_revision = Digest("invalid".to_owned());
        let mut too_many = context.clone();
        too_many.references =
            vec![
                context.references[0].clone();
                rift_protocol::documentation::DOCUMENTATION_SYMBOL_REFERENCES_MAX as usize + 1
            ];
        for (refused, target) in [
            (&bad_revision, &symbol),
            (&too_many, &symbol),
            (&context, &SymbolId("invalid".to_owned())),
        ] {
            let error = super::validate_documentation_context(refused, target)
                .expect_err("invalid context bounds");
            assert_refusal(
                &error,
                DocumentationViolation::LimitExceeded,
                "documentation",
            );
        }
    }

    #[test]
    fn context_accepts_exact_excerpt_budget_and_refuses_one_more_byte() {
        let text =
            "x".repeat(rift_protocol::documentation::DOCUMENTATION_EXCERPT_BYTES_MAX as usize);
        let (collection, symbol) = reference_collection(&text);
        let mut context =
            crate::documentation::documentation_context(&collection, &symbol, |_| Some(&text));
        assert_eq!(
            context.references[0].excerpt.as_deref(),
            Some(text.as_str())
        );
        assert!(context.references[1].excerpt.is_none());
        super::validate_documentation_context(&context, &symbol).expect("exact excerpt budget");
        context.references[1].excerpt = Some("x".to_owned());
        let error = super::validate_documentation_context(&context, &symbol)
            .expect_err("total excerpt budget exceeded");
        assert_refusal(&error, DocumentationViolation::LimitExceeded, "excerpt");
    }

    #[cfg(feature = "collector")]
    #[test]
    fn source_omissions_accept_exact_count_and_refuse_additional_sources() {
        use rift_protocol::documentation::{DOCUMENTATION_SOURCES_MAX, DocumentationWarningKind};

        let omitted = source("missing.md", "").identity;
        let mut candidate = index(Vec::new());
        candidate.coverage.selected = DOCUMENTATION_SOURCES_MAX - 1;
        candidate.coverage.omitted = DOCUMENTATION_SOURCES_MAX - 1;
        let collection = DocumentationCollection::new(candidate)
            .expect("bounded omitted sources")
            .with_source_omissions(vec![(
                omitted.clone(),
                DocumentationWarningKind::SourceUnavailable,
            )])
            .expect("exact source bound");
        assert_eq!(
            collection.index().coverage.selected,
            DOCUMENTATION_SOURCES_MAX
        );
        assert_eq!(
            collection.index().coverage.omitted,
            DOCUMENTATION_SOURCES_MAX
        );
        assert_eq!(collection.index().warnings[0].source, omitted);
        let error = collection
            .with_source_omissions(vec![(
                omitted.clone(),
                DocumentationWarningKind::SourceUnavailable,
            )])
            .expect_err("one source above the bound");
        assert_refusal(&error, DocumentationViolation::LimitExceeded, "sources");

        let error = DocumentationCollection::new(index(Vec::new()))
            .expect("empty collection")
            .with_source_omissions(vec![
                (omitted, DocumentationWarningKind::SourceUnavailable);
                DOCUMENTATION_SOURCES_MAX as usize + 1
            ])
            .expect_err("omission list above the bound");
        assert_refusal(&error, DocumentationViolation::LimitExceeded, "sources");
    }

    #[test]
    fn publication_refuses_missing_reference_targets_and_reversed_references() {
        let (collection, _) = reference_collection("Thing Thing");
        let base = collection.index().clone();
        let mut missing = base.clone();
        missing.references[0].block = content_digest(b"missing block");
        let error = DocumentationCollection::new(missing).expect_err("missing reference target");
        assert_refusal(
            &error,
            DocumentationViolation::MissingTarget,
            "reference.block",
        );

        let mut unresolved = base.clone();
        unresolved
            .unresolved_references
            .push(DocumentationReferenceCandidate {
                block: content_digest(b"missing block"),
                range: TextRange { start: 0, end: 5 },
                authored: "Thing".to_owned(),
                language: None,
                reason: DocumentationUnresolvedReason::Missing,
            });
        let error = DocumentationCollection::new(unresolved).expect_err("missing candidate block");
        assert_refusal(
            &error,
            DocumentationViolation::MissingTarget,
            "reference.block",
        );

        let mut reversed = base;
        reversed.references.reverse();
        let error = DocumentationCollection::new(reversed).expect_err("references out of order");
        assert_refusal(&error, DocumentationViolation::Order, "references");
    }

    fn source(path: &str, text: &str) -> DocumentationSource {
        DocumentationSource {
            identity: DocumentationContentIdentity {
                source: DocumentationSourceIdentity::Project {
                    path: ProjectPath(path.to_owned()),
                },
                cell: None,
            },
            revision: content_digest(b"tree"),
            content_digest: content_digest(text.as_bytes()),
            origin: SymbolOrigin {
                location: Some(SourceLocationKind::Project),
                package: None,
                runtime: None,
                source_kind: SourceKind::Authored,
            },
            format: DocumentationSourceFormat::Markdown,
            media_type: "text/markdown".to_owned(),
            selection: DocumentationSelectionReason::Workspace,
            byte_length: text.len() as u64,
            language: None,
            physical_ranges: Vec::new(),
            license: None,
        }
    }

    fn block(source: &DocumentationSource) -> DocumentationBlock {
        DocumentationBlock {
            identity: content_digest(b"block"),
            source: source.identity.clone(),
            content_digest: source.content_digest.clone(),
            heading_path: Vec::new(),
            range: TextRange { start: 0, end: 11 },
            line: 1,
            kind: DocumentationBlockKind::Prose,
            language: None,
            chunks: Vec::new(),
            symbol: None,
        }
    }

    fn index(sources: Vec<DocumentationSource>) -> DocumentationIndex {
        let selected = u32::try_from(sources.len()).expect("fixture source count");
        let selection_digest =
            super::super::input::source_selection_digest(sources.iter()).expect("selection digest");
        let blocks = sources.iter().map(block).collect();
        DocumentationIndex {
            documentation_revision: documentation_revision(),
            selection_digest,
            sources,
            blocks,
            links: Vec::new(),
            references: Vec::new(),
            unresolved_references: Vec::new(),
            coverage: DocumentationCoverage {
                selected,
                parsed: selected,
                ..DocumentationCoverage::default()
            },
            warnings: Vec::new(),
        }
    }

    fn link(block: &DocumentationBlock, authored: &str) -> DocumentationLink {
        DocumentationLink {
            block: block.identity.clone(),
            authored: authored.to_owned(),
            range: TextRange { start: 1, end: 4 },
            resolution: DocumentationLinkResolution::Unresolved {
                reason: DocumentationUnresolvedReason::Missing,
            },
        }
    }

    #[test]
    fn fresh_publication_applies_accepted_source_count() {
        use crate::documentation::DocumentationLimits;
        use rift_protocol::documentation::DocumentationConfiguration;

        let mut candidate = index(vec![
            source("first.md", "hello world"),
            source("second.md", "hello there"),
        ]);
        candidate.blocks[1].identity = content_digest(b"second block");
        let configuration = DocumentationConfiguration {
            max_sources: 1,
            ..DocumentationConfiguration::default()
        };
        let limits = DocumentationLimits::from_configuration(&configuration)
            .expect("accepted documentation limits");
        let failure = DocumentationCollection::new_with_limits(candidate.clone(), Some(limits))
            .expect_err("candidate exceeds accepted source count");
        assert_refusal(&failure, DocumentationViolation::LimitExceeded, "sources");
        let configuration = DocumentationConfiguration {
            max_sources: 2,
            ..configuration
        };
        let limits = DocumentationLimits::from_configuration(&configuration)
            .expect("accepted documentation limits");
        let accepted = DocumentationCollection::new_with_limits(candidate.clone(), Some(limits))
            .expect("candidate fits accepted source count");
        assert_eq!(accepted.index(), &candidate);
        let accepted = DocumentationCollection::new_with_limits(candidate.clone(), None)
            .expect("candidate fits protocol ceilings");
        assert_eq!(accepted.index(), &candidate);
    }

    #[test]
    fn stored_projection_keeps_old_and_current_revisions() {
        use crate::documentation::DocumentationProjection;

        let old_revision = Digest("0123abcd".to_owned());
        assert_ne!(old_revision, documentation_revision());
        let mut old_index = index(vec![source("old.md", "hello world")]);
        old_index.documentation_revision = old_revision.clone();
        let error = DocumentationCollection::new(old_index.clone())
            .expect_err("fresh publication refuses stored revision");
        assert_refusal(
            &error,
            DocumentationViolation::Revision,
            "documentation_revision",
        );
        let error = DocumentationCollection::new_with_limits(
            old_index.clone(),
            Some(crate::documentation::DocumentationLimits::default()),
        )
        .expect_err("fresh limits constructor refuses stored revision");
        assert_refusal(
            &error,
            DocumentationViolation::Revision,
            "documentation_revision",
        );
        let old = DocumentationCollection::from_candidate_blocks(
            old_revision.clone(),
            old_index.sources.clone(),
            old_index.blocks.clone(),
        )
        .expect("stored projection accepts captured revision");
        assert_eq!(old.index(), &old_index);

        let mut current_index = index(vec![source("current.md", "hello there")]);
        current_index.blocks[0].identity = content_digest(b"current block");
        let current =
            DocumentationCollection::new(current_index.clone()).expect("current publication");
        let held = [&old, &current];
        let projection = DocumentationProjection::from_collections(&held).expect("mixed revisions");
        for expected in [&old_index, &current_index] {
            let identity = rift_ranking::DocumentIdentity::for_documentation_block(
                &expected.blocks[0].identity.0,
            )
            .expect("stored block identity");
            let hit = projection.hit(&identity).expect("projected stored block");
            assert_eq!(hit.documentation_revision, expected.documentation_revision);
            assert_eq!(hit.block, expected.blocks[0]);
            assert_eq!(hit.source, expected.sources[0]);
            super::validate_documentation_hit(&hit).expect("stored hit validates");
        }
        assert!(DocumentationProjection::from_collections(&[&old, &old]).is_err());
    }

    #[test]
    fn stored_projection_preserves_structural_refusals() {
        let base = index(vec![source("README.md", "hello world")]);
        let old = Digest("0123abcd".to_owned());
        for revision in [Digest("invalid".to_owned()), Digest("ABCDEF01".to_owned())] {
            let error = DocumentationCollection::from_candidate_blocks(
                revision,
                base.sources.clone(),
                base.blocks.clone(),
            )
            .expect_err("invalid stored revision");
            assert_refusal(
                &error,
                DocumentationViolation::Revision,
                "documentation_revision",
            );
        }
        let mut invalid_origin = base.clone();
        invalid_origin.sources[0].origin.location = None;
        let mut invalid_range = base.clone();
        invalid_range.blocks[0].range.end = 12;
        let mut missing_source = base.clone();
        missing_source.blocks[0].source = source("missing.md", "hello world").identity;
        let mut duplicate_source = base.clone();
        duplicate_source
            .sources
            .push(duplicate_source.sources[0].clone());
        let mut duplicate_block = base.clone();
        duplicate_block
            .blocks
            .push(duplicate_block.blocks[0].clone());
        let mut source_bytes = base.clone();
        source_bytes.sources[0].byte_length =
            u64::from(rift_protocol::documentation::DOCUMENTATION_SOURCE_BYTES_CEILING) + 1;
        for refused in [
            invalid_origin,
            invalid_range,
            missing_source,
            duplicate_source,
            duplicate_block,
            source_bytes,
        ] {
            assert!(
                DocumentationCollection::from_candidate_blocks(
                    old.clone(),
                    refused.sources,
                    refused.blocks,
                )
                .is_err()
            );
        }
        let ceiling = u64::from(rift_protocol::documentation::DOCUMENTATION_SOURCE_BYTES_CEILING);
        let count = usize::try_from(
            rift_protocol::documentation::DOCUMENTATION_TOTAL_BYTES_CEILING / ceiling,
        )
        .expect("bounded source count")
            + 1;
        let sources = (0..count)
            .map(|position| {
                let mut retained = source(&format!("docs/{position}.md"), "hello world");
                retained.byte_length = ceiling;
                retained
            })
            .collect();
        assert!(DocumentationCollection::from_candidate_blocks(old, sources, Vec::new()).is_err());
    }

    fn refused_field(candidate: DocumentationIndex, expected: &str) {
        let error = DocumentationCollection::new(candidate).expect_err("invalid candidate");
        assert_eq!(
            crate::documentation::failure::context_value(&error, "field").as_deref(),
            Some(expected)
        );
    }

    #[test]
    fn candidate_validation_covers_sources_links_warnings_and_revisions() {
        let source = source("README.md", "hello world");
        let mut candidate = index(vec![source]);
        candidate.links.push(link(&candidate.blocks[0], "next.md"));
        let accepted = DocumentationCollection::new(candidate.clone()).expect("valid index");
        assert_eq!(accepted.index(), &candidate);

        let mut missing_link_block = candidate.clone();
        missing_link_block.links[0].block = content_digest(b"missing");
        assert_eq!(
            crate::documentation::failure::violation(
                &DocumentationCollection::new(missing_link_block).expect_err("missing link block")
            ),
            DocumentationViolation::MissingTarget
        );

        let mut invalid_source = candidate.clone();
        invalid_source.sources[0].origin.location = None;
        assert_eq!(
            crate::documentation::failure::violation(
                &DocumentationCollection::new(invalid_source).expect_err("invalid source origin")
            ),
            DocumentationViolation::Origin
        );

        let mut bad_selection = candidate.clone();
        bad_selection.selection_digest = content_digest(b"other selection");
        assert_eq!(
            crate::documentation::failure::violation(
                &DocumentationCollection::new(bad_selection).expect_err("mismatched selection")
            ),
            DocumentationViolation::Digest
        );

        let mut bad_revision = candidate.clone();
        bad_revision.documentation_revision = Digest("invalid".to_owned());
        assert_eq!(
            crate::documentation::failure::violation(
                &DocumentationCollection::new(bad_revision).expect_err("stale revision")
            ),
            DocumentationViolation::Revision
        );
    }

    #[test]
    fn invalid_candidate_does_not_replace_prior_complete_collection() {
        let source = source("README.md", "hello world");
        let mut active = DocumentationCollection::new(index(vec![source])).expect("prior");
        let prior = active.index().clone();
        let mut candidate = prior.clone();
        candidate
            .warnings
            .push(rift_protocol::documentation::DocumentationWarning {
                source: candidate.sources[0].identity.clone(),
                stage: rift_protocol::documentation::DocumentationStage::Extract,
                kind: rift_protocol::documentation::DocumentationWarningKind::OmittedRange,
                count: 0,
            });
        match DocumentationCollection::new(candidate) {
            Err(error) => assert_eq!(
                crate::documentation::failure::violation(&error),
                DocumentationViolation::Range
            ),
            Ok(replacement) => active = replacement,
        }
        assert_eq!(active.index(), &prior);
    }

    #[test]
    fn reverse_references_require_canonical_symbols_and_keep_exact_lookup() {
        let source = source("README.md", "hello world");
        let mut candidate = index(vec![source]);
        let target = SymbolId("rift://symbol/rust/crates/rift/src/lib.rs/Thing".to_owned());
        candidate.references.push(DocumentationReference {
            identity: content_digest(b"reference"),
            block: candidate.blocks[0].identity.clone(),
            target: target.clone(),
            range: TextRange { start: 6, end: 11 },
            authored: "Thing".to_owned(),
            evidence: DocumentationReferenceEvidence::UniqueName,
        });
        let accepted = DocumentationCollection::new(candidate.clone()).expect("valid reference");
        assert_eq!(accepted.references_to(&target).count(), 1);
        assert_eq!(
            accepted
                .references_to(&SymbolId("invalid".to_owned()))
                .count(),
            0
        );

        candidate.references[0].target = SymbolId("invalid".to_owned());
        assert_eq!(
            crate::documentation::failure::violation(
                &DocumentationCollection::new(candidate).expect_err("invalid symbol")
            ),
            DocumentationViolation::Identity
        );
    }

    #[test]
    fn resolved_link_targets_and_warning_sources_are_validated() {
        let source = source("README.md", "hello world");
        let mut candidate = index(vec![source]);
        candidate
            .links
            .push(link(&candidate.blocks[0], "README.md"));
        candidate.links[0].resolution = DocumentationLinkResolution::Resolved {
            target: DocumentationTarget::Source {
                source: candidate.sources[0].identity.clone(),
                range: TextRange { start: 0, end: 11 },
            },
        };
        candidate
            .warnings
            .push(rift_protocol::documentation::DocumentationWarning {
                source: DocumentationContentIdentity {
                    source: DocumentationSourceIdentity::Project {
                        path: ProjectPath("missing.md".to_owned()),
                    },
                    cell: None,
                },
                stage: rift_protocol::documentation::DocumentationStage::Source,
                kind: rift_protocol::documentation::DocumentationWarningKind::SourceUnavailable,
                count: 1,
            });
        assert!(DocumentationCollection::new(candidate.clone()).is_ok());

        let mut invalid_target = candidate.clone();
        invalid_target.links[0].resolution = DocumentationLinkResolution::Resolved {
            target: DocumentationTarget::Symbol {
                symbol: SymbolId("invalid".to_owned()),
            },
        };
        assert_eq!(
            crate::documentation::failure::violation(
                &DocumentationCollection::new(invalid_target).expect_err("invalid symbol target")
            ),
            DocumentationViolation::Identity
        );

        let mut duplicate_warning = candidate;
        let warning = duplicate_warning.warnings[0].clone();
        duplicate_warning.warnings.push(warning);
        assert_eq!(
            crate::documentation::failure::violation(
                &DocumentationCollection::new(duplicate_warning).expect_err("duplicate warning")
            ),
            DocumentationViolation::Identity
        );
    }

    #[test]
    fn zero_width_link_range_at_block_boundary_is_valid() {
        let source_record = source("README.md", "hello world");
        let mut candidate = index(vec![source_record]);
        let mut boundary_link = link(&candidate.blocks[0], "next.md");
        boundary_link.range = TextRange { start: 0, end: 0 };
        candidate.links.push(boundary_link);

        assert!(DocumentationCollection::new(candidate).is_ok());
    }

    #[test]
    fn changes_report_source_and_link_replacements() {
        let old_source = source("README.md", "hello world");
        let mut old = index(vec![old_source.clone()]);
        old.links.push(link(&old.blocks[0], "next.md"));
        let previous = DocumentationCollection::new(old).expect("previous");

        let new_source = source("README.md", "hello there");
        let mut current = index(vec![new_source]);
        current.links.push(link(&current.blocks[0], "other.md"));
        current.links[0].resolution = DocumentationLinkResolution::Resolved {
            target: DocumentationTarget::Source {
                source: current.sources[0].identity.clone(),
                range: TextRange { start: 0, end: 11 },
            },
        };
        let current = DocumentationCollection::new(current).expect("current");
        let changes = current.changes_from(Some(&previous));
        assert_eq!(changes.sources.replaced, vec![old_source.identity]);
        assert_eq!(changes.links.replaced.len(), 1);
        assert!(changes.links.added.is_empty());
        assert!(changes.links.removed.is_empty());
    }

    #[test]
    fn publication_total_source_bytes_are_bounded() {
        let source_bytes =
            u64::from(rift_protocol::documentation::DOCUMENTATION_SOURCE_BYTES_CEILING);
        let source_count = usize::try_from(
            rift_protocol::documentation::DOCUMENTATION_TOTAL_BYTES_CEILING / source_bytes,
        )
        .expect("fixture source count")
            + 1;
        let mut sources = Vec::with_capacity(source_count);
        for index in 0..source_count {
            let mut source = source(&format!("docs/{index:08}.md"), "hello world");
            source.byte_length = source_bytes;
            sources.push(source);
        }
        let candidate = index(sources);
        assert_eq!(
            crate::documentation::failure::violation(
                &DocumentationCollection::new(candidate).expect_err("aggregate bytes over bound")
            ),
            DocumentationViolation::LimitExceeded
        );
    }

    #[test]
    fn candidate_count_coverage_and_source_order_refusals_are_explicit() {
        let source_record = source("README.md", "hello world");
        let base = index(vec![source_record.clone()]);

        let mut over_count = base.clone();
        over_count.warnings =
            vec![
                rift_protocol::documentation::DocumentationWarning {
                    source: source_record.identity.clone(),
                    stage: rift_protocol::documentation::DocumentationStage::Extract,
                    kind: rift_protocol::documentation::DocumentationWarningKind::OmittedRange,
                    count: 1,
                };
                rift_protocol::documentation::DOCUMENTATION_WARNINGS_CEILING as usize + 1
            ];
        refused_field(over_count, "warnings");

        let mut bad_coverage = base;
        bad_coverage.coverage.selected += 1;
        refused_field(bad_coverage, "coverage");

        let mut out_of_order = index(vec![
            source("a.md", "hello world"),
            source("b.md", "hello world"),
        ]);
        out_of_order.sources.reverse();
        refused_field(out_of_order, "sources");
    }

    #[test]
    fn a_refused_link_names_its_own_reason() {
        let base = index(vec![source("README.md", "hello world")]);
        let refusal = |links: Vec<DocumentationLink>| {
            let mut candidate = base.clone();
            candidate.links = links;
            let error = DocumentationCollection::new(candidate).expect_err("refused link");
            crate::documentation::failure::violation(&error)
        };
        let accepted = link(&base.blocks[0], "next.md");
        let mut outside = accepted.clone();
        outside.range.end = base.blocks[0].range.end + 1;
        let mut past_bound = accepted.clone();
        past_bound.authored =
            "x".repeat(rift_protocol::documentation::DOCUMENTATION_TEXT_BYTES_CEILING as usize + 1);

        assert_eq!(
            refusal(vec![accepted.clone(), accepted]),
            DocumentationViolation::Identity
        );
        assert_eq!(refusal(vec![outside]), DocumentationViolation::Range);
        assert_eq!(
            refusal(vec![past_bound]),
            DocumentationViolation::LimitExceeded
        );
    }

    #[test]
    fn block_link_and_reference_edges_refuse_invalid_ranges() {
        let source_record = source("README.md", "hello world");
        let base = index(vec![source_record.clone()]);

        let mut bad_block = base.clone();
        bad_block.blocks[0].range.end = 0;
        refused_field(bad_block, "block.range");

        let mut bad_heading = base.clone();
        bad_heading.blocks[0].heading_path.push(
            rift_protocol::documentation::DocumentationHeading {
                level: 0,
                name: "Guide".to_owned(),
            },
        );
        refused_field(bad_heading, "heading_path");

        let mut bad_link = base.clone();
        bad_link.links.push(link(&bad_link.blocks[0], "next.md"));
        bad_link.links.push(bad_link.links[0].clone());
        refused_field(bad_link, "link");

        let mut outside_link = base.clone();
        let mut authored = link(&outside_link.blocks[0], "next.md");
        authored.range.end = outside_link.blocks[0].range.end + 1;
        outside_link.links.push(authored);
        refused_field(outside_link, "link");

        let mut bad_reference = base;
        bad_reference.references.push(DocumentationReference {
            identity: content_digest(b"reference"),
            block: bad_reference.blocks[0].identity.clone(),
            target: SymbolId(rift_core::symbol_identity("rust", "src/lib.rs", "Thing")),
            range: TextRange { start: 0, end: 12 },
            authored: "Thing".to_owned(),
            evidence: DocumentationReferenceEvidence::UniqueName,
        });
        refused_field(bad_reference, "reference.range");

        let mut bad_candidate = index(vec![source_record]);
        bad_candidate
            .unresolved_references
            .push(DocumentationReferenceCandidate {
                block: bad_candidate.blocks[0].identity.clone(),
                range: TextRange { start: 0, end: 5 },
                authored: "Thing".to_owned(),
                language: Some(rift_protocol::read::Language {
                    name: "invalid language".to_owned(),
                    dialect: None,
                }),
                reason: rift_protocol::documentation::DocumentationUnresolvedReason::Missing,
            });
        refused_field(bad_candidate, "reference.range");
    }
}
