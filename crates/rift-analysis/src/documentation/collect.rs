//! Extracts range metadata from selected source owners and existing syntax facts.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::line::{line_of, line_starts, lines_inclusive};
use rift_protocol::documentation::{
    DocumentationBlock, DocumentationBlockKind, DocumentationCoverage, DocumentationDigest,
    DocumentationFieldsOmitted, DocumentationHeading, DocumentationIndex, DocumentationLink,
    DocumentationLinkResolution, DocumentationReference, DocumentationReferenceCandidate,
    DocumentationSourceFormat, DocumentationStage, DocumentationUnresolvedReason,
    DocumentationWarning, DocumentationWarningKind, NotebookCellKind,
};
use rift_protocol::read::TextRange;
use rift_syntax::{
    ByteRange, MarkdownBlockKind, MarkdownSyntaxProvider, SyntaxFacts, SyntaxProvider, SyntaxSource,
};

use super::identity::{canonical_digest, content_digest};
use super::input::{slice, source_file_path};
use super::{
    DocumentationCollection, DocumentationDeclaration, DocumentationInput, DocumentationSourceSet,
};
use rift_error::{RiftError, errors};

/// Collects metadata without acquiring bytes or retaining another text copy.
///
/// Existing Markdown syntax is reused when supplied. A caller without syntax facts lets
/// this pass own the one Markdown parse. Sources, blocks, links, and references have
/// protocol bounds; ordered range lookups avoid comparing every block with every chunk.
///
/// # Errors
///
/// Refuses malformed source facts, invalid parser ranges, or output exceeding a bound.
pub fn collect_documentation(
    sources: &DocumentationSourceSet<'_>,
    declarations: &[DocumentationDeclaration<'_>],
) -> Result<DocumentationCollection, RiftError> {
    collect_documentation_incremental(None, sources, declarations)
}

/// Collects metadata while reusing parser facts from one prior process-local build.
///
/// Resolution updates blocks whose input or recorded dependency changed.
/// Cached parser facts remain bounded by the source and collection limits.
///
/// # Errors
///
/// Refuses malformed source facts, invalid parser ranges, or output exceeding a bound.
pub fn collect_documentation_incremental(
    previous: Option<&DocumentationCollection>,
    sources: &DocumentationSourceSet<'_>,
    declarations: &[DocumentationDeclaration<'_>],
) -> Result<DocumentationCollection, RiftError> {
    super::references::validate_reference_counts(declarations.len(), 0)?;
    let attached = attached_declaration_facts(sources, declarations);
    let (mut output, cache) = collect_source_facts(previous, sources, &attached)?;
    let records = sources
        .sources()
        .iter()
        .map(|input| input.source().clone())
        .collect::<Vec<_>>();
    let resolution_cache = resolve_collected(previous, declarations, &records, &mut output)?;
    let collection = build_collection(sources, records, output, cache, resolution_cache)?;
    record_fields_omitted(previous, &collection);
    Ok(collection)
}

/// Records how many fields the collection left out, when that differs from the prior build.
fn record_fields_omitted(
    previous: Option<&DocumentationCollection>,
    collection: &DocumentationCollection,
) {
    let omitted = collection.index().coverage.fields_omitted;
    let before = previous
        .map(|previous| previous.index().coverage.fields_omitted)
        .unwrap_or_default();
    if omitted == before {
        return;
    }
    rift_tracing::warn!(
        component = "documentation",
        operation = "documentation.fields_omitted",
        limit_exceeded = omitted.limit_exceeded,
        omitted_range = omitted.omitted_range,
        "documentation fields left out of their sources"
    );
}

// Limit the heap used by validated partitions independently of collected facts.
const PREPARED_PARTITIONS_BYTES_MAX: usize = 8 * 1024 * 1024;

/// One source's extraction key and facts: reused from `previous` when the key matches,
/// extracted otherwise.
type ExtractedSource = Result<(DocumentationDigest, Arc<Collected>), RiftError>;
type AttachedDeclarations<'source> =
    BTreeMap<&'source rift_protocol::documentation::DocumentationContentIdentity, AttachedSymbols>;
type AttachedSymbols = BTreeMap<(u64, u64), BTreeSet<rift_protocol::read::SymbolAddress>>;

/// Extracts every source's facts, in source order.
///
/// Each source's facts depend on its own bytes and the declarations alone, so with the
/// `parallel` feature they are extracted across the rayon pool; the merge that applies
/// the collection's bounds stays in source order.
fn extract_sources(
    previous: Option<&DocumentationCollection>,
    sources: &[DocumentationInput<'_>],
    attached: &AttachedDeclarations<'_>,
) -> Vec<ExtractedSource> {
    let extract = |input: &DocumentationInput<'_>| -> ExtractedSource {
        let empty = AttachedSymbols::new();
        let symbols = attached.get(&input.source().identity).unwrap_or(&empty);
        let key = extraction_key(input, symbols)?;
        let facts = previous
            .and_then(DocumentationCollection::extraction_cache)
            .and_then(|previous| previous.sources.get(&input.source().identity))
            .filter(|cached| cached.key == key)
            .map_or_else(
                || extract_source_facts(input, symbols),
                |cached| Ok(Arc::clone(&cached.facts)),
            )?;
        Ok((key, facts))
    };
    #[cfg(feature = "parallel")]
    {
        use rayon::prelude::{IntoParallelRefIterator, ParallelIterator};
        sources.par_iter().map(extract).collect()
    }
    #[cfg(not(feature = "parallel"))]
    sources.iter().map(extract).collect()
}

fn collect_source_facts(
    previous: Option<&DocumentationCollection>,
    sources: &DocumentationSourceSet<'_>,
    attached: &AttachedDeclarations<'_>,
) -> Result<(Collected<DocumentationBlock>, ExtractionCache), RiftError> {
    let mut output = Collected::<DocumentationBlock> {
        limits: sources.limits(),
        ..Collected::default()
    };
    let mut cache = ExtractionCache::default();
    let extracted = extract_sources(previous, sources.sources(), attached);
    for (input, extracted) in sources.sources().iter().zip(extracted) {
        let (key, facts) = extracted?;
        if merge_source(input, &mut output, &facts)
            && cache
                .warning_count
                .checked_add(facts.warnings.len())
                .is_some_and(|count| count <= sources.limits().warnings_max as usize)
        {
            cache.warning_count += facts.warnings.len();
            let prepared = input
                .prepared(PREPARED_PARTITIONS_BYTES_MAX.saturating_sub(cache.prepared_bytes))
                .map(|(prepared, bytes)| {
                    cache.prepared_bytes += bytes;
                    prepared
                });
            cache.sources.insert(
                input.source().identity.clone(),
                CachedSource {
                    key,
                    facts,
                    prepared,
                },
            );
        }
    }
    Ok((output, cache))
}

fn resolve_collected(
    previous: Option<&DocumentationCollection>,
    declarations: &[DocumentationDeclaration<'_>],
    records: &[rift_protocol::documentation::DocumentationSource],
    output: &mut Collected<DocumentationBlock>,
) -> Result<Option<super::resolution::ResolutionCache>, RiftError> {
    let input = super::resolution::ResolutionInput {
        sources: records,
        blocks: &output.blocks,
        resolvable_links: &output.links,
        fixed_unresolved_links: &output.unresolved_links,
        fragments: &output.fragments,
        candidates: &output.candidates,
        declarations,
    };
    let resolved = super::resolution::ResolutionCache::resolve(
        previous.and_then(DocumentationCollection::resolution_cache),
        &input,
    )?;
    let mut links = resolved.resolvable_links;
    links.extend(resolved.fixed_unresolved_links);
    let references = resolved.references;
    let unresolved_references = resolved.unresolved_references;
    let resolution_cache = resolved.next_cache;
    output.blocks.sort_by(|a, b| {
        (&a.source, a.range.start, a.kind, &a.identity).cmp(&(
            &b.source,
            b.range.start,
            b.kind,
            &b.identity,
        ))
    });
    output.links = links;
    output.references = references;
    output.unresolved_references = unresolved_references;
    output.unresolved_links.clear();
    output.fragments.clear();
    output.candidates.clear();
    Ok(resolution_cache)
}

fn build_collection(
    sources: &DocumentationSourceSet<'_>,
    records: Vec<rift_protocol::documentation::DocumentationSource>,
    output: Collected<DocumentationBlock>,
    cache: ExtractionCache,
    resolution_cache: Option<super::resolution::ResolutionCache>,
) -> Result<DocumentationCollection, RiftError> {
    let selected = u32::try_from(sources.sources().len()).map_err(|_| {
        errors::analysis::documentation_limit_exceeded()
            .field("sources")
            .error()
    })?;
    DocumentationCollection::new_with_limits(
        DocumentationIndex {
            documentation_revision: super::documentation_revision(),
            selection_digest: sources.selection_digest().clone(),
            sources: records,
            blocks: output.blocks,
            links: output.links,
            references: output.references,
            unresolved_references: output.unresolved_references,
            coverage: DocumentationCoverage {
                selected,
                parsed: selected - output.omitted,
                omitted: output.omitted,
                truncated: 0,
                fields_omitted: output.fields_omitted,
            },
            warnings: output.warnings,
        },
        Some(sources.limits()),
    )
    .map(|collection| {
        collection
            .with_extraction_cache(cache)
            .with_resolution_cache(resolution_cache)
    })
}

#[derive(Clone, Debug)]
pub(super) struct Collected<B = CollectedBlock> {
    limits: super::DocumentationLimits,
    blocks: Vec<B>,
    links: Vec<DocumentationLink>,
    unresolved_links: Vec<DocumentationLink>,
    references: Vec<DocumentationReference>,
    unresolved_references: Vec<DocumentationReferenceCandidate>,
    fragments: Vec<super::DocumentationFragment>,
    candidates: Vec<DocumentationReferenceCandidate>,
    warnings: Vec<DocumentationWarning>,
    fields_omitted: DocumentationFieldsOmitted,
    omitted: u32,
}

impl<B> Default for Collected<B> {
    fn default() -> Self {
        Self {
            limits: super::DocumentationLimits::default(),
            blocks: Vec::new(),
            links: Vec::new(),
            unresolved_links: Vec::new(),
            references: Vec::new(),
            unresolved_references: Vec::new(),
            fragments: Vec::new(),
            candidates: Vec::new(),
            warnings: Vec::new(),
            fields_omitted: DocumentationFieldsOmitted::default(),
            omitted: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct CollectedBlock {
    identity: DocumentationDigest,
    content_digest: DocumentationDigest,
    heading_path: Vec<DocumentationHeading>,
    range: TextRange,
    line: u64,
    kind: DocumentationBlockKind,
    language: Option<String>,
    symbol: Option<rift_protocol::read::SymbolAddress>,
}

impl CollectedBlock {
    fn to_documentation_block(&self, input: &DocumentationInput<'_>) -> DocumentationBlock {
        let source_chunks = input.chunks();
        let chunk_start =
            source_chunks.partition_point(|chunk| chunk.range.end <= self.range.start);
        let chunk_end = source_chunks.partition_point(|chunk| chunk.range.start < self.range.end);
        let chunks = source_chunks[chunk_start..chunk_end].to_vec();
        DocumentationBlock {
            identity: self.identity.clone(),
            source: input.source().identity.clone(),
            content_digest: self.content_digest.clone(),
            heading_path: self.heading_path.clone(),
            range: self.range.clone(),
            line: self.line,
            kind: self.kind,
            language: self.language.clone(),
            chunks,
            symbol: self.symbol.clone(),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct ExtractionCache {
    pub(super) sources:
        BTreeMap<rift_protocol::documentation::DocumentationContentIdentity, CachedSource>,
    warning_count: usize,
    prepared_bytes: usize,
}

mod admission;
mod retained_size;

#[derive(Debug)]
pub(super) struct CachedSource {
    pub(super) key: DocumentationDigest,
    pub(super) facts: Arc<Collected>,
    pub(super) prepared: Option<super::input::PreparedInput>,
}

type AttachedSyntaxFacts = Option<(
    String,
    Vec<(rift_protocol::read::SymbolAddress, Vec<(u64, u64)>)>,
)>;

fn extraction_key(
    input: &DocumentationInput<'_>,
    symbols: &AttachedSymbols,
) -> Result<DocumentationDigest, RiftError> {
    let syntax_facts = attached_syntax_facts(input, symbols);
    canonical_digest(&(
        input.source(),
        input.chunks(),
        input.limits(),
        super::documentation_revision(),
        syntax_facts,
    ))
}

fn attached_syntax_facts(
    input: &DocumentationInput<'_>,
    symbols: &AttachedSymbols,
) -> AttachedSyntaxFacts {
    let syntax = input.syntax()?;
    let mut facts = Vec::new();
    if input.source().format == DocumentationSourceFormat::AttachedComment {
        facts.extend(
            syntax
                .symbols()
                .iter()
                .filter(|symbol| !symbol.documentation_ranges.is_empty())
                .filter_map(|symbol| {
                    let identity = attached_identity(symbols, symbol)?;
                    Some((
                        identity,
                        symbol
                            .documentation_ranges
                            .iter()
                            .map(|range| (range.start, range.end))
                            .collect(),
                    ))
                }),
        );
    }
    Some((syntax.language().identity_segment(), facts))
}

fn attached_identity(
    symbols: &AttachedSymbols,
    symbol: &rift_syntax::SyntaxSymbol,
) -> Option<rift_protocol::read::SymbolAddress> {
    let mut identities = symbols
        .get(&(symbol.range.start, symbol.range.end))
        .into_iter()
        .chain(symbols.get(&(symbol.item_range.start, symbol.item_range.end)))
        .flatten();
    let identity = identities.next()?;
    identities
        .all(|other| other == identity)
        .then(|| identity.clone())
}

#[cfg(test)]
mod attachment_tests {
    use super::{AttachedSymbols, attached_identity};

    #[test]
    fn attachment_directory_matches_both_ranges_and_keeps_distinct_identities() {
        use crate::documentation::collect_tests::{canonical_symbol, input};
        use crate::documentation::{DocumentationDeclaration, DocumentationSourceSet};
        use rift_protocol::read::TextRange;
        use rift_syntax::{RustSyntaxProvider, SyntaxLimits, SyntaxProvider, SyntaxSource};

        let path = rift_core::ProjectPath::new("lib.rs").expect("source path");
        let text = "/// Compass documentation.\npub struct Compass;\npub struct Needle;\n";
        let syntax = RustSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(rift_core::FileDigest::of(text.as_bytes())),
                },
                SyntaxLimits::default(),
            )
            .expect("Rust syntax");
        let sources = DocumentationSourceSet::new(vec![
            input("lib.rs", text)
                .with_syntax(&syntax)
                .expect("source with syntax"),
            input("guide.md", "Guide"),
        ])
        .expect("selected sources");
        let owner = |path| {
            &sources
                .sources()
                .iter()
                .find(|input| {
                    super::source_file_path(input.source())
                        .is_ok_and(|owner| owner.as_str() == path)
                })
                .expect("source")
                .source()
                .identity
        };
        let selected = owner("lib.rs");
        let prose = owner("guide.md");
        let compass = syntax
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "Compass")
            .expect("compass");
        let needle = syntax
            .symbols()
            .iter()
            .find(|symbol| symbol.name == "Needle")
            .expect("needle");
        let first = canonical_symbol("rust", "example", "First");
        let second = canonical_symbol("rust", "example", "Second");
        let declaration = |symbol, owner, range: rift_syntax::ByteRange| {
            DocumentationDeclaration::new(
                symbol,
                syntax.language(),
                "item",
                "item",
                owner,
                TextRange {
                    start: range.start,
                    end: range.end,
                },
            )
            .expect("declaration")
        };
        let declarations = [
            declaration(&first, selected, compass.item_range),
            declaration(&first, prose, compass.range),
            declaration(&second, selected, compass.range),
            declaration(&first, selected, compass.item_range),
            declaration(&second, selected, needle.range),
        ];
        let attached = super::attached_declaration_facts(&sources, &declarations);
        assert_eq!(attached.len(), 1);
        let ranges = &attached[selected];
        assert_eq!(
            ranges[&(compass.range.start, compass.range.end)],
            [second].into()
        );
        assert_eq!(
            ranges[&(compass.item_range.start, compass.item_range.end)],
            [first].into()
        );
        assert!(!ranges.contains_key(&(needle.range.start, needle.range.end)));
        assert!(attached_identity(ranges, compass).is_none());
    }

    #[test]
    fn attached_identity_accepts_original_item_range_and_refuses_distinct_ids() {
        let language = rift_syntax::ShippedLanguage::Rust.language();
        let path = rift_core::ProjectPath::new("src/lib.rs").expect("source path");
        let text = "/// Original comment.\npub fn start() {}\n";
        let document = rift_syntax::registry::provider_for_language(&language)
            .expect("Rust provider")
            .analyze(
                rift_syntax::SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(rift_core::FileDigest::of(text.as_bytes())),
                },
                rift_syntax::SyntaxLimits::default(),
            )
            .expect("original syntax facts");
        let symbol = &document.facts().symbols()[0];
        assert_ne!(symbol.range, symbol.item_range);
        let identity = |name: &str| {
            let identity = crate::PackageAnalyzer::symbol_address(
                &(rift_protocol::identity::SymbolNamespace::Local),
                &language,
                &rift_protocol::identity::SymbolPath::declaration(
                    vec!["fixture".to_owned()],
                    vec![name.to_owned()],
                ),
            )
            .expect("canonical current identity");
            rift_protocol::read::SymbolAddress::parse(identity.as_str()).expect("symbol FQDN")
        };
        let start = identity("start");
        let mut attached = AttachedSymbols::new();
        attached.insert(
            (symbol.item_range.start, symbol.item_range.end),
            std::collections::BTreeSet::from([start.clone()]),
        );
        assert_eq!(attached_identity(&attached, symbol), Some(start.clone()));
        attached.insert(
            (symbol.range.start, symbol.range.end),
            std::collections::BTreeSet::from([start.clone()]),
        );
        assert_eq!(attached_identity(&attached, symbol), Some(start));
        attached.insert(
            (symbol.item_range.start, symbol.item_range.end),
            std::collections::BTreeSet::from([identity("other")]),
        );
        assert!(attached_identity(&attached, symbol).is_none());
        assert_eq!(
            document.source_identity(),
            Some(&rift_core::FileDigest::of(text.as_bytes()))
        );
    }
}

fn attached_declaration_facts<'source>(
    sources: &'source DocumentationSourceSet<'_>,
    declarations: &[DocumentationDeclaration<'_>],
) -> AttachedDeclarations<'source> {
    let mut attached: AttachedDeclarations<'source> = BTreeMap::new();
    for input in sources.sources() {
        if input.source().format != DocumentationSourceFormat::AttachedComment {
            continue;
        }
        let Some(syntax) = input.syntax() else {
            continue;
        };
        let ranges = attached.entry(&input.source().identity).or_default();
        for symbol in syntax
            .symbols()
            .iter()
            .filter(|symbol| !symbol.documentation_ranges.is_empty())
        {
            for range in [symbol.range, symbol.item_range] {
                ranges.entry((range.start, range.end)).or_default();
            }
        }
    }
    // Attached comments only read the name and item ranges of documented syntax rows.
    // Use every admitted row at those ranges, including conflicting identities.
    if !attached.is_empty() {
        for group in declarations.chunk_by(|left, right| left.source() == right.source()) {
            let Some(ranges) = attached.get_mut(group[0].source()) else {
                continue;
            };
            for declaration in group {
                let range = declaration.range();
                if let Some(identities) = ranges.get_mut(&(range.start, range.end)) {
                    identities.insert(declaration.symbol().clone());
                }
            }
        }
    }
    attached
}

fn extract_source_facts(
    input: &DocumentationInput<'_>,
    symbols: &AttachedSymbols,
) -> Result<Arc<Collected>, RiftError> {
    let mut facts = Collected {
        limits: input.limits(),
        ..Collected::default()
    };
    if let Err(error) = extract_source(input, symbols, &mut facts) {
        let Some(kind) = recoverable_source_error(input, &error) else {
            return error.fail();
        };
        facts = Collected {
            limits: input.limits(),
            ..Collected::default()
        };
        facts.omitted = 1;
        warn(input, &mut facts, kind, 1);
    }
    admission::leave_out_refused_fields(input, &mut facts)?;
    Ok(Arc::new(facts))
}

fn merge_source(
    input: &DocumentationInput<'_>,
    output: &mut Collected<DocumentationBlock>,
    facts: &Collected,
) -> bool {
    let fits = output.blocks.len().saturating_add(facts.blocks.len())
        <= output.limits.blocks_max as usize
        && output
            .links
            .len()
            .saturating_add(output.unresolved_links.len())
            .saturating_add(facts.links.len())
            .saturating_add(facts.unresolved_links.len())
            <= output.limits.references_max as usize
        && output.fragments.len().saturating_add(facts.fragments.len())
            <= output.limits.references_max as usize
        && output
            .candidates
            .len()
            .saturating_add(facts.candidates.len())
            <= output.limits.references_max as usize;
    if !fits {
        output.omitted = output.omitted.saturating_add(1);
        warn(input, output, DocumentationWarningKind::LimitExceeded, 1);
        return false;
    }
    output.blocks.extend(
        facts
            .blocks
            .iter()
            .map(|block| block.to_documentation_block(input)),
    );
    output.links.extend(facts.links.iter().cloned());
    output
        .unresolved_links
        .extend(facts.unresolved_links.iter().cloned());
    output.fragments.extend(facts.fragments.iter().cloned());
    output.candidates.extend(facts.candidates.iter().cloned());
    for warning in &facts.warnings {
        warn(input, output, warning.kind, warning.count);
    }
    output.omitted = output.omitted.saturating_add(facts.omitted);
    output.fields_omitted.limit_exceeded = output
        .fields_omitted
        .limit_exceeded
        .saturating_add(facts.fields_omitted.limit_exceeded);
    output.fields_omitted.omitted_range = output
        .fields_omitted
        .omitted_range
        .saturating_add(facts.fields_omitted.omitted_range);
    true
}

fn recoverable_source_error(
    input: &DocumentationInput<'_>,
    error: &RiftError,
) -> Option<DocumentationWarningKind> {
    match error.slug().as_str() {
        "rift.analysis.documentation_limit_exceeded" => {
            Some(DocumentationWarningKind::LimitExceeded)
        }
        "rift.analysis.documentation_format_invalid"
            if error
                .context()
                .any(|(key, value)| key == "field" && value == "markdown")
                && matches!(
                    input.source().format,
                    DocumentationSourceFormat::Markdown | DocumentationSourceFormat::Mdx
                ) =>
        {
            Some(DocumentationWarningKind::MalformedSource)
        }
        _ => None,
    }
}

fn extract_source(
    input: &DocumentationInput<'_>,
    symbols: &AttachedSymbols,
    output: &mut Collected,
) -> Result<(), RiftError> {
    use DocumentationSourceFormat as Format;
    match input.source().format {
        Format::Markdown | Format::Mdx => extract_markdown(input, output),
        Format::Notebook => extract_cell(input, output),
        Format::Text => extract_text(input, output),
        Format::RestructuredText => extract_rst(input, output),
        Format::AttachedComment => extract_attached_comments(input, symbols, output),
    }
}

fn extract_attached_comments(
    input: &DocumentationInput<'_>,
    symbols: &AttachedSymbols,
    output: &mut Collected,
) -> Result<(), RiftError> {
    let Some(syntax) = input.syntax() else {
        output.omitted += 1;
        warn(
            input,
            output,
            DocumentationWarningKind::UnsupportedFormat,
            1,
        );
        return Ok(());
    };
    let starts = line_starts(input.text());
    let mut ordinals = BTreeMap::new();
    for symbol in syntax
        .symbols()
        .iter()
        .filter(|symbol| !symbol.documentation_ranges.is_empty())
    {
        let Some(symbol_identity) = attached_identity(symbols, symbol) else {
            continue;
        };
        for range in &symbol.documentation_ranges {
            let draft = BlockDraft {
                range: TextRange {
                    start: range.start,
                    end: range.end,
                },
                line: line_of(&starts, range.start),
                kind: DocumentationBlockKind::Prose,
                structure: "attached_comment",
                headings: Vec::new(),
                language: None,
                symbol: Some(symbol_identity.clone()),
            };
            append_block(input, output, draft, &mut ordinals)?;
        }
    }
    Ok(())
}

fn extract_rst(input: &DocumentationInput<'_>, output: &mut Collected) -> Result<(), RiftError> {
    let path = source_file_path(input.source())?;
    let facts = super::rst::extract_rst_facts_with_limits(input.text(), &path, input.limits())?;
    let mut ordinals = BTreeMap::new();
    let mut blocks = BTreeMap::new();
    for fact in facts.blocks {
        let kind = match fact.kind {
            super::rst::RstBlockKind::Prose => DocumentationBlockKind::Prose,
            super::rst::RstBlockKind::Code => DocumentationBlockKind::Code,
        };
        let key = (fact.range.start, fact.range.end);
        let headings = fact
            .heading_path
            .into_iter()
            .map(|heading| DocumentationHeading {
                level: heading.level,
                name: heading.name,
            })
            .collect();
        let draft = BlockDraft {
            range: fact.range,
            line: fact.line,
            kind,
            structure: fact.structure,
            headings,
            language: fact.language,
            symbol: None,
        };
        blocks.insert(key, append_block(input, output, draft, &mut ordinals)?);
    }
    append_rst_targets_and_links(input, output, &blocks, &facts.targets, facts.links)?;
    warn(
        input,
        output,
        DocumentationWarningKind::MalformedSource,
        facts.error_ranges.len() as u64,
    );
    warn(
        input,
        output,
        DocumentationWarningKind::OmittedRange,
        facts.omitted_ranges.len() as u64,
    );
    Ok(())
}

fn append_rst_targets_and_links(
    input: &DocumentationInput<'_>,
    output: &mut Collected,
    blocks: &BTreeMap<(u64, u64), DocumentationDigest>,
    target_facts: &[super::rst::RstTargetFact],
    links: Vec<super::rst::RstLinkFact>,
) -> Result<(), RiftError> {
    let mut targets = BTreeMap::<String, RstReferenceTarget>::new();
    for target in target_facts {
        if target.name.is_empty() {
            continue;
        }
        let value = target.destination.as_ref().map_or_else(
            || RstReferenceTarget::Fragment(target.name.clone()),
            |destination| RstReferenceTarget::Destination(destination.clone()),
        );
        let key = rst_reference_name(&target.name);
        targets
            .entry(key)
            .and_modify(|value| *value = RstReferenceTarget::Ambiguous)
            .or_insert(value);
        if target.destination.is_none() {
            if output.fragments.len() >= output.limits.references_max as usize {
                return errors::analysis::documentation_limit_exceeded()
                    .field("fragments")
                    .fail();
            }
            output.fragments.push(super::DocumentationFragment {
                source: input.source().identity.clone(),
                name: target.name.clone(),
                range: target.range.clone(),
            });
        }
    }
    for link in links {
        let Some(block) = blocks.get(&(link.block_range.start, link.block_range.end)) else {
            continue;
        };
        if output.links.len() + output.unresolved_links.len()
            >= output.limits.references_max as usize
        {
            return errors::analysis::documentation_limit_exceeded()
                .field("links")
                .fail();
        }
        let (authored, resolution) = match link.kind {
            super::rst::RstLinkKind::Destination => (link.authored, None),
            super::rst::RstLinkKind::Reference => match targets
                .get(&rst_reference_name(&link.authored))
            {
                Some(RstReferenceTarget::Destination(destination)) => (destination.clone(), None),
                Some(RstReferenceTarget::Fragment(name)) => (format!("#{name}"), None),
                Some(RstReferenceTarget::Ambiguous) => (
                    link.authored,
                    Some(DocumentationLinkResolution::Unresolved {
                        reason: DocumentationUnresolvedReason::Ambiguous,
                    }),
                ),
                None => (
                    link.authored,
                    Some(DocumentationLinkResolution::Unresolved {
                        reason: DocumentationUnresolvedReason::Missing,
                    }),
                ),
            },
        };
        let is_unresolved = resolution.is_some();
        let record = DocumentationLink {
            block: block.clone(),
            authored,
            range: link.range,
            resolution: resolution.unwrap_or(DocumentationLinkResolution::Unresolved {
                reason: DocumentationUnresolvedReason::Missing,
            }),
        };
        if is_unresolved {
            output.unresolved_links.push(record);
        } else {
            output.links.push(record);
        }
    }
    Ok(())
}

enum RstReferenceTarget {
    Destination(String),
    Fragment(String),
    Ambiguous,
}

fn rst_reference_name(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn extract_cell(input: &DocumentationInput<'_>, output: &mut Collected) -> Result<(), RiftError> {
    match input.source().identity.cell.as_ref().map(|cell| cell.kind) {
        Some(NotebookCellKind::Markdown) => extract_markdown(input, output),
        Some(NotebookCellKind::Code) => {
            if input.text().is_empty() {
                return Ok(());
            }
            let language = input
                .source()
                .language
                .as_ref()
                .map(|language| language.name.clone());
            let draft = BlockDraft {
                range: TextRange {
                    start: 0,
                    end: input.source().byte_length,
                },
                line: 1,
                kind: DocumentationBlockKind::Code,
                structure: "code",
                headings: Vec::new(),
                language,
                symbol: None,
            };
            append_block(input, output, draft, &mut BTreeMap::new()).map(|_| ())
        }
        None => errors::analysis::documentation_notebook_invalid()
            .field("cell")
            .fail(),
    }
}

fn markdown_facts(input: &DocumentationInput<'_>) -> Result<Arc<SyntaxFacts>, RiftError> {
    if let Some(syntax) = input.shared_syntax() {
        if syntax.markdown_facts().is_none() {
            return errors::analysis::documentation_format_invalid()
                .field("syntax")
                .fail();
        }
        let accepted = input.limits();
        let bounds_accepted = syntax.syntax_limits().is_some_and(|bounds| {
            bounds.syntax_elements_max() <= accepted.syntax_elements_max as usize
                && bounds.syntax_depth_max() <= accepted.depth_max as usize
        });
        if bounds_accepted {
            return Ok(Arc::clone(syntax));
        }
    }
    let path = source_file_path(input.source())?;
    let document = MarkdownSyntaxProvider::default()
        .analyze(
            SyntaxSource {
                path: &path,
                text: input.text(),
                identity: super::input::source_identity(input.source()),
            },
            input.limits().syntax()?,
        )
        .map_err(|error| {
            errors::analysis::documentation_format_invalid()
                .field("markdown")
                .source(error)
                .error()
        })?;
    Ok(document.into_facts())
}

fn extract_markdown(
    input: &DocumentationInput<'_>,
    output: &mut Collected,
) -> Result<(), RiftError> {
    let syntax = markdown_facts(input)?;
    let facts = syntax.markdown_facts().ok_or_else(|| {
        errors::analysis::documentation_format_invalid()
            .field("syntax")
            .error()
    })?;
    let filtered;
    let facts = if input.source().format == DocumentationSourceFormat::Mdx {
        filtered = facts.for_mdx(input.text());
        &filtered
    } else {
        facts
    };
    let mut ordinals = BTreeMap::new();
    let mut block_ranges = BTreeMap::new();
    for fact in facts.blocks() {
        let range = wire_range(fact.range);
        if slice(input.text(), &range)?.trim().is_empty() {
            continue;
        }
        let headings = facts
            .heading_path(fact.heading)
            .into_iter()
            .map(|heading| {
                syntax
                    .symbols()
                    .get(heading.symbol_index)
                    .map(|symbol| DocumentationHeading {
                        level: u32::from(heading.level),
                        name: symbol.qualified_name.clone(),
                    })
                    .ok_or_else(|| {
                        errors::analysis::documentation_range_invalid()
                            .field("heading")
                            .error()
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let kind = match fact.kind {
            MarkdownBlockKind::Prose => DocumentationBlockKind::Prose,
            MarkdownBlockKind::Code => DocumentationBlockKind::Code,
        };
        let draft = BlockDraft {
            range,
            line: fact.line,
            kind,
            structure: structure_name(fact.structure),
            headings,
            language: fact.code_language.clone(),
            symbol: None,
        };
        let identity = append_block(input, output, draft, &mut ordinals)?;
        block_ranges.insert((fact.range.start, fact.range.end), identity);
    }
    append_markdown_references(input, output, facts, &block_ranges)?;
    warn(
        input,
        output,
        DocumentationWarningKind::MalformedSource,
        facts.error_ranges().len() as u64,
    );
    warn(
        input,
        output,
        DocumentationWarningKind::OmittedRange,
        facts.omitted_ranges().len() as u64,
    );
    Ok(())
}

fn structure_name(structure: rift_syntax::MarkdownBlockStructure) -> &'static str {
    use rift_syntax::MarkdownBlockStructure as Structure;
    match structure {
        Structure::Heading => "heading",
        Structure::Paragraph => "paragraph",
        Structure::List => "list",
        Structure::Table => "table",
        Structure::BlockQuote => "block_quote",
        Structure::Code => "code",
        Structure::LinkDefinition => "link_definition",
    }
}

fn append_markdown_references(
    input: &DocumentationInput<'_>,
    output: &mut Collected,
    facts: &rift_syntax::MarkdownFacts,
    blocks: &BTreeMap<(u64, u64), DocumentationDigest>,
) -> Result<(), RiftError> {
    for candidate in facts.reference_candidates() {
        let Some(block) = blocks.get(&(candidate.block_range.start, candidate.block_range.end))
        else {
            continue;
        };
        if output.candidates.len() >= output.limits.references_max as usize {
            return errors::analysis::documentation_limit_exceeded()
                .field("references")
                .fail();
        }
        output.candidates.push(DocumentationReferenceCandidate {
            block: block.clone(),
            range: wire_range(candidate.range),
            authored: slice(input.text(), &wire_range(candidate.range))?.to_owned(),
            language: None,
            reason: DocumentationUnresolvedReason::Missing,
        });
    }
    let definitions = markdown_definitions(input.text(), facts)?;
    for link in facts.links() {
        append_markdown_link(input, output, link, blocks, &definitions)?;
    }
    Ok(())
}

fn append_markdown_link(
    input: &DocumentationInput<'_>,
    output: &mut Collected,
    link: &rift_syntax::MarkdownLinkFact,
    blocks: &BTreeMap<(u64, u64), DocumentationDigest>,
    definitions: &BTreeMap<String, String>,
) -> Result<(), RiftError> {
    let Some(block) = blocks.get(&(link.block_range.start, link.block_range.end)) else {
        return Ok(());
    };
    let (authored, resolvable) = markdown_destination(input.text(), link, definitions)?;
    let Some(authored) = authored else {
        return Ok(());
    };
    if output.links.len() + output.unresolved_links.len() >= output.limits.references_max as usize {
        return errors::analysis::documentation_limit_exceeded()
            .field("links")
            .fail();
    }
    let links = if resolvable {
        &mut output.links
    } else {
        &mut output.unresolved_links
    };
    links.push(DocumentationLink {
        block: block.clone(),
        authored,
        range: wire_range(link.range),
        resolution: DocumentationLinkResolution::Unresolved {
            reason: DocumentationUnresolvedReason::Missing,
        },
    });
    Ok(())
}

fn markdown_definitions(
    text: &str,
    facts: &rift_syntax::MarkdownFacts,
) -> Result<BTreeMap<String, String>, RiftError> {
    let mut definitions = BTreeMap::new();
    for link in facts
        .links()
        .iter()
        .filter(|link| link.kind == rift_syntax::MarkdownLinkKind::ReferenceDefinition)
    {
        let (Some(label), Some(destination)) = (link.label_range, link.destination_range) else {
            continue;
        };
        let label = reference_label(slice(text, &wire_range(label))?);
        let destination = slice(text, &wire_range(destination))?.to_owned();
        definitions.entry(label).or_insert(destination);
    }
    Ok(definitions)
}

fn reference_label(label: &str) -> String {
    label
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn markdown_destination(
    text: &str,
    link: &rift_syntax::MarkdownLinkFact,
    definitions: &BTreeMap<String, String>,
) -> Result<(Option<String>, bool), RiftError> {
    if let Some(destination) = link.destination_range {
        return Ok((
            Some(slice(text, &wire_range(destination))?.to_owned()),
            true,
        ));
    }
    let Some(label) = link.label_range else {
        return Ok((None, false));
    };
    let authored = slice(text, &wire_range(label))?;
    match definitions.get(&reference_label(authored)) {
        Some(destination) => Ok((Some(destination.clone()), true)),
        None => Ok((Some(authored.to_owned()), false)),
    }
}

struct BlockDraft {
    range: TextRange,
    line: u64,
    kind: DocumentationBlockKind,
    structure: &'static str,
    headings: Vec<DocumentationHeading>,
    language: Option<String>,
    symbol: Option<rift_protocol::read::SymbolAddress>,
}

fn append_block(
    input: &DocumentationInput<'_>,
    output: &mut Collected,
    draft: BlockDraft,
    ordinals: &mut BTreeMap<String, u32>,
) -> Result<DocumentationDigest, RiftError> {
    let exact = slice(input.text(), &draft.range)?;
    if output.blocks.len() >= output.limits.blocks_max as usize {
        return errors::analysis::documentation_limit_exceeded()
            .field("blocks")
            .fail();
    }
    let key = canonical_digest(&(&draft.headings, draft.structure, draft.kind))?.0;
    let ordinal = ordinals.entry(key).or_default();
    *ordinal += 1;
    let identity = canonical_digest(&(
        &input.source().identity,
        &draft.headings,
        draft.structure,
        draft.kind,
        *ordinal,
    ))?;
    let digest = content_digest(exact.as_bytes());
    output.blocks.push(CollectedBlock {
        identity: identity.clone(),
        content_digest: digest,
        heading_path: draft.headings,
        range: draft.range,
        line: draft.line,
        kind: draft.kind,
        language: draft.language,
        symbol: draft.symbol,
    });
    Ok(identity)
}

fn extract_text(input: &DocumentationInput<'_>, output: &mut Collected) -> Result<(), RiftError> {
    let starts = line_starts(input.text());
    let mut range_start = None;
    let mut offset = 0_u64;
    let mut ordinals = BTreeMap::new();
    for line in lines_inclusive(input.text()) {
        if line.trim().is_empty() {
            append_paragraph(
                input,
                output,
                range_start.take(),
                offset,
                &starts,
                &mut ordinals,
            )?;
        } else {
            range_start.get_or_insert(offset);
        }
        offset += line.len() as u64;
    }
    append_paragraph(input, output, range_start, offset, &starts, &mut ordinals)
}

fn append_paragraph(
    input: &DocumentationInput<'_>,
    output: &mut Collected,
    start: Option<u64>,
    end: u64,
    starts: &[usize],
    ordinals: &mut BTreeMap<String, u32>,
) -> Result<(), RiftError> {
    let Some(start) = start else {
        return Ok(());
    };
    let draft = BlockDraft {
        range: TextRange { start, end },
        line: line_of(starts, start),
        kind: DocumentationBlockKind::Prose,
        structure: "paragraph",
        headings: Vec::new(),
        language: None,
        symbol: None,
    };
    append_block(input, output, draft, ordinals).map(|_| ())
}

fn warn<B>(
    input: &DocumentationInput<'_>,
    output: &mut Collected<B>,
    kind: DocumentationWarningKind,
    count: u64,
) {
    if count == 0 {
        return;
    }
    if let Some(existing) = output.warnings.iter_mut().find(|warning| {
        warning.source == input.source().identity
            && warning.stage == DocumentationStage::Extract
            && warning.kind == kind
    }) {
        existing.count = existing.count.saturating_add(count);
        return;
    }
    if output.warnings.len() >= output.limits.warnings_max as usize {
        return;
    }
    output.warnings.push(DocumentationWarning {
        source: input.source().identity.clone(),
        stage: DocumentationStage::Extract,
        kind,
        count,
    });
}

fn wire_range(range: ByteRange) -> TextRange {
    TextRange {
        start: range.start,
        end: range.end,
    }
}

#[cfg(test)]
mod tests {
    use rift_protocol::documentation::{
        DocumentationBlockKind, DocumentationChunk, DocumentationContentIdentity,
        DocumentationSelectionReason, DocumentationSource, DocumentationSourceFormat,
        DocumentationSourceIdentity,
    };
    use rift_protocol::read::{
        ProjectPath, SourceKind, SourceLocationKind, SymbolOrigin, TextRange,
    };

    use super::{BlockDraft, Collected, CollectedBlock, append_block};
    use crate::documentation::{DocumentationInput, DocumentationViolation, content_digest};

    fn input(text: &str) -> DocumentationInput<'_> {
        let source = DocumentationSource {
            identity: DocumentationContentIdentity {
                source: DocumentationSourceIdentity::Project {
                    path: ProjectPath("README.md".to_owned()),
                },
                cell: None,
            },
            revision: content_digest(b"revision"),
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
        };
        let chunks = crate::text_chunks(text, 16)
            .into_iter()
            .enumerate()
            .map(|(index, chunk)| DocumentationChunk {
                identity: format!("README.md#{index}"),
                range: TextRange {
                    start: chunk.byte_offset(),
                    end: chunk.byte_offset() + chunk.content().len() as u64,
                },
            })
            .collect();
        DocumentationInput::new(source, text)
            .expect("source")
            .with_chunks(chunks)
            .expect("partition")
    }

    fn collected_block(range: TextRange, input: &DocumentationInput<'_>) -> CollectedBlock {
        let mut output = Collected::default();
        append_block(
            input,
            &mut output,
            BlockDraft {
                range,
                line: 1,
                kind: DocumentationBlockKind::Prose,
                structure: "paragraph",
                headings: Vec::new(),
                language: None,
                symbol: None,
            },
            &mut std::collections::BTreeMap::new(),
        )
        .expect("valid block");
        output.blocks.pop().expect("collected block")
    }

    #[test]
    fn documentation_block_copies_only_intersecting_chunks() {
        let one_input = input("x");
        let one = collected_block(TextRange { start: 0, end: 1 }, &one_input)
            .to_documentation_block(&one_input);
        assert_eq!(one.chunks, one_input.chunks().to_vec());
        assert_eq!(one.chunks.len(), 1);
        assert_eq!(one.chunks.capacity(), 1);

        let split_input = input("abcdefghijklmnopq");
        let crossing = collected_block(TextRange { start: 15, end: 17 }, &split_input)
            .to_documentation_block(&split_input);
        assert_eq!(crossing.chunks, split_input.chunks().to_vec());
        assert_eq!(crossing.chunks.len(), 2);
        assert_eq!(crossing.chunks.capacity(), 2);

        let first = collected_block(TextRange { start: 0, end: 16 }, &split_input)
            .to_documentation_block(&split_input);
        assert_eq!(first.chunks, split_input.chunks()[..1]);
        assert_eq!(first.chunks.capacity(), 1);

        let second = collected_block(TextRange { start: 16, end: 17 }, &split_input)
            .to_documentation_block(&split_input);
        assert_eq!(second.chunks, split_input.chunks()[1..]);
        assert_eq!(second.chunks.capacity(), 1);

        let empty = collected_block(TextRange { start: 17, end: 17 }, &split_input)
            .to_documentation_block(&split_input);
        assert!(empty.chunks.is_empty());
        assert_eq!(empty.chunks.capacity(), 0);
    }

    #[test]
    fn invalid_block_range_remains_a_refusal() {
        let text = "abc\n";
        let source = DocumentationSource {
            identity: DocumentationContentIdentity {
                source: DocumentationSourceIdentity::Project {
                    path: ProjectPath("README.md".to_owned()),
                },
                cell: None,
            },
            revision: content_digest(b"revision"),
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
        };
        let input = DocumentationInput::new(source, text).expect("source");
        let error = append_block(
            &input,
            &mut Collected::default(),
            BlockDraft {
                range: TextRange { start: 0, end: 99 },
                line: 1,
                kind: DocumentationBlockKind::Prose,
                structure: "paragraph",
                headings: Vec::new(),
                language: None,
                symbol: None,
            },
            &mut std::collections::BTreeMap::new(),
        )
        .expect_err("invalid range");
        assert_eq!(
            crate::documentation::failure::violation(&error),
            DocumentationViolation::Range
        );
    }
}
