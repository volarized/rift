use std::collections::{HashMap, HashSet};
use std::ops::ControlFlow;

use rift_core::ProjectPath;
use rift_error::errors;
use tree_sitter::{Node, ParseOptions, ParseState, Parser, Point, Range, Tree};

use crate::document::{ByteRange, SyntaxDocument};
use crate::extract;
use crate::failure::RiftError;
use crate::provider::{SyntaxLimits, SyntaxSource};

/// Maximum Tree-sitter progress callbacks for one Markdown source.
pub const MARKDOWN_PROGRESS_CALLBACKS_MAX: usize = 131_072;
/// Maximum byte ranges supplied to inline parses for one Markdown source.
pub const MARKDOWN_INLINE_RANGES_MAX: usize = 65_536;

/// Kind of searchable content a Markdown block carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MarkdownBlockKind {
    /// Authored prose or a heading.
    Prose,
    /// A fenced or indented code block.
    Code,
}

/// Structure of one Markdown block.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MarkdownBlockStructure {
    /// A heading line.
    Heading,
    /// A paragraph.
    Paragraph,
    /// A list and its items.
    List,
    /// A table.
    Table,
    /// A block quote.
    BlockQuote,
    /// A fenced or indented code block.
    Code,
    /// An authored link reference definition.
    LinkDefinition,
}

/// One block range and its heading context.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MarkdownBlockFact {
    /// Half-open byte range in the original source.
    pub range: ByteRange,
    /// One-based source line at `range.start`.
    pub line: u64,
    /// Whether this block carries prose or code.
    pub kind: MarkdownBlockKind,
    /// Grammar structure represented by this block.
    pub structure: MarkdownBlockStructure,
    /// Index of the innermost heading in [`MarkdownFacts::headings`].
    pub heading: Option<usize>,
    /// Declared language on a fenced code block.
    pub code_language: Option<String>,
}

/// One Markdown heading linked to its syntax declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MarkdownHeadingFact {
    /// Index of this heading in [`SyntaxDocument::symbols`].
    pub symbol_index: usize,
    /// Half-open byte range of the heading line.
    pub range: ByteRange,
    /// Heading level, from 1 through 6 for ATX headings and 1 or 2 for setext headings.
    pub level: u8,
    /// Parent heading index, when nested under another heading.
    pub parent: Option<usize>,
}

/// Kind of authored Markdown link fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum MarkdownLinkKind {
    /// An inline link or image destination.
    Authored,
    /// A link reference definition.
    ReferenceDefinition,
    /// A use of a link reference definition.
    ReferenceUse,
}

/// One authored link or link reference and its source ranges.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MarkdownLinkFact {
    /// Kind of link fact.
    pub kind: MarkdownLinkKind,
    /// Range of the block that contains this link.
    pub block_range: ByteRange,
    /// Half-open source range of the link syntax.
    pub range: ByteRange,
    /// Half-open range of an authored destination, when present.
    pub destination_range: Option<ByteRange>,
    /// Half-open range of the destination fragment, without its `#` marker.
    pub fragment_range: Option<ByteRange>,
    /// Half-open range of a reference label, when present.
    pub label_range: Option<ByteRange>,
}

/// One inline code span that can name a declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MarkdownReferenceCandidate {
    /// Range of the block that contains this candidate.
    pub block_range: ByteRange,
    /// Half-open range of inline code contents, without delimiters.
    pub range: ByteRange,
}

mod retained_size;

/// Markdown structure and edge facts from one syntax document.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MarkdownFacts {
    blocks: Vec<MarkdownBlockFact>,
    headings: Vec<MarkdownHeadingFact>,
    links: Vec<MarkdownLinkFact>,
    reference_candidates: Vec<MarkdownReferenceCandidate>,
    error_ranges: Vec<ByteRange>,
    omitted_ranges: Vec<ByteRange>,
}

impl MarkdownFacts {
    /// Returns blocks in source order.
    #[must_use]
    pub fn blocks(&self) -> &[MarkdownBlockFact] {
        &self.blocks
    }

    /// Returns headings in source order.
    #[must_use]
    pub fn headings(&self) -> &[MarkdownHeadingFact] {
        &self.headings
    }

    /// Returns links and link references in source order.
    #[must_use]
    pub fn links(&self) -> &[MarkdownLinkFact] {
        &self.links
    }

    /// Returns inline code candidates in source order.
    #[must_use]
    pub fn reference_candidates(&self) -> &[MarkdownReferenceCandidate] {
        &self.reference_candidates
    }

    /// Returns parser error ranges.
    #[must_use]
    pub fn error_ranges(&self) -> &[ByteRange] {
        &self.error_ranges
    }

    /// Returns ranges omitted by the selected metadata policy.
    #[must_use]
    pub fn omitted_ranges(&self) -> &[ByteRange] {
        &self.omitted_ranges
    }

    /// Resolves an ordered heading path from its innermost heading index.
    #[must_use]
    pub fn heading_path(&self, heading: Option<usize>) -> Vec<&MarkdownHeadingFact> {
        let mut path = Vec::new();
        let mut current = heading;
        while let Some(index) = current {
            let Some(item) = self.headings.get(index) else {
                break;
            };
            path.push(item);
            current = item.parent;
        }
        path.reverse();
        path
    }

    /// Applies the conservative MDX metadata filter to these Markdown facts.
    ///
    /// `source` must be the bytes used to produce these facts. The filter omits a prose
    /// block with MDX markers outside inline code, or whose first token is `import` or
    /// `export`. It does not parse MDX.
    #[must_use]
    pub fn for_mdx(&self, source: &str) -> Self {
        let mut kept_blocks = Vec::with_capacity(self.blocks.len());
        let mut omitted_ranges = self.omitted_ranges.clone();
        let mut omitted_headings = vec![false; self.headings.len()];
        for (index, block) in self.blocks.iter().enumerate() {
            if mdx_block_is_omitted(block, source, &self.reference_candidates) {
                omitted_ranges.push(block.range);
                if block.structure == MarkdownBlockStructure::Heading
                    && let Some(heading_index) = self
                        .headings
                        .iter()
                        .position(|heading| heading.range == block.range)
                {
                    omitted_headings[heading_index] = true;
                }
            } else {
                kept_blocks.push((index, block.clone()));
            }
        }

        let mut heading_remap = vec![None; self.headings.len()];
        let mut headings = Vec::new();
        for (index, heading) in self.headings.iter().enumerate() {
            if omitted_headings[index] {
                continue;
            }
            let mapped_parent =
                nearest_kept_heading(heading.parent, &omitted_headings, &self.headings)
                    .and_then(|parent| heading_remap.get(parent).copied().flatten());
            heading_remap[index] = Some(headings.len());
            headings.push(MarkdownHeadingFact {
                parent: mapped_parent,
                ..*heading
            });
        }

        let mut facts = self.clone();
        facts.blocks.clear();
        facts.headings = headings;
        for (_, mut block) in kept_blocks {
            block.heading = nearest_kept_heading(block.heading, &omitted_headings, &self.headings)
                .and_then(|heading| heading_remap.get(heading).copied().flatten());
            facts.blocks.push(block);
        }
        let kept_block_ranges = facts
            .blocks
            .iter()
            .map(|block| block.range)
            .collect::<HashSet<_>>();
        facts
            .links
            .retain(|link| kept_block_ranges.contains(&link.block_range));
        facts
            .reference_candidates
            .retain(|candidate| kept_block_ranges.contains(&candidate.block_range));
        facts.omitted_ranges = sorted_unique_ranges(omitted_ranges);
        facts
    }
}

/// One parsed inline tree and the block range whose inline bytes it covers.
#[derive(Debug)]
pub(crate) struct InlineTreeFact {
    parent_id: usize,
    ranges: Vec<Range>,
    tree: Tree,
    base_depth: usize,
}

/// One block tree and its inline trees, parsed under one progress budget.
#[derive(Debug)]
pub(crate) struct MarkdownTrees {
    pub(crate) block: Tree,
    pub(crate) inline: Vec<InlineTreeFact>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct MarkdownParseBounds {
    pub(crate) progress_callbacks_max: usize,
    pub(crate) inline_ranges_max: usize,
}

impl MarkdownParseBounds {
    pub(crate) const fn default() -> Self {
        Self {
            progress_callbacks_max: MARKDOWN_PROGRESS_CALLBACKS_MAX,
            inline_ranges_max: MARKDOWN_INLINE_RANGES_MAX,
        }
    }
}

/// Parses Markdown block and inline trees under one callback and range bound.
pub(crate) fn parse_markdown_trees(
    source: SyntaxSource<'_>,
    limits: SyntaxLimits,
    bounds: MarkdownParseBounds,
) -> Result<MarkdownTrees, RiftError> {
    let block_language: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
    let inline_language: tree_sitter::Language = tree_sitter_md::INLINE_LANGUAGE.into();
    let mut callback_budget = ProgressBudget::new(bounds.progress_callbacks_max, limits);
    let block = parse_block_tree(source, &block_language, &mut callback_budget)?;
    let fact_kinds = markdown_fact_kinds(&block_language, &inline_language);
    let block_syntax_elements = bounded_tree_syntax_elements(
        block.root_node(),
        0,
        source.path,
        ElementBound::whole(limits),
        limits.syntax_depth_max(),
    )?;
    let (inline_syntax_elements, inline_ranges) =
        inline_range_plan(source.path, &block_syntax_elements, fact_kinds, bounds)?;
    let inline = parse_inline_trees(
        source,
        &inline_language,
        inline_syntax_elements,
        inline_ranges,
        &mut callback_budget,
    )?;
    check_combined_syntax_element_bound(source.path, limits, block_syntax_elements.len(), &inline)?;
    Ok(MarkdownTrees { block, inline })
}

fn parse_block_tree(
    source: SyntaxSource<'_>,
    language: &tree_sitter::Language,
    callback_budget: &mut ProgressBudget,
) -> Result<Tree, RiftError> {
    let mut parser = Parser::new();
    parser.set_language(language).map_err(|_| {
        errors::syntax::incompatible_grammar()
            .grammar_abi_version(language.abi_version())
            .runtime_abi_min(tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION)
            .runtime_abi_max(tree_sitter::LANGUAGE_VERSION)
            .error()
    })?;
    let limits = callback_budget.limits;
    let mut input = |byte: usize, _point: Point| crate::held_tree::input(source.text, byte, limits);
    let tree = {
        let mut progress = |_: &ParseState| callback_budget.call();
        parser.parse_with_options(
            &mut input,
            None,
            Some(ParseOptions::new().progress_callback(&mut progress)),
        )
    };
    tree.ok_or_else(|| {
        callback_budget
            .exhausted_error(source.path)
            .unwrap_or_else(|| errors::syntax::parse_cancelled().path(source.path).error())
    })
}

fn inline_range_plan<'tree>(
    path: &ProjectPath,
    block_syntax_elements: &'tree [BoundedElement<'tree>],
    kinds: &MarkdownFactKinds,
    bounds: MarkdownParseBounds,
) -> Result<(Vec<&'tree BoundedElement<'tree>>, Vec<Vec<Range>>), RiftError> {
    let inline_syntax_elements: Vec<_> = block_syntax_elements
        .iter()
        .filter(|syntax_element| {
            syntax_element.syntax_element.kind_id() == kinds.inline
                || syntax_element.syntax_element.kind_id() == kinds.pipe_table_cell
        })
        .collect();
    let inline_ranges = inline_syntax_elements
        .iter()
        .map(|syntax_element| {
            inline_parse_ranges(syntax_element.syntax_element, kinds.block_continuation)
        })
        .collect::<Vec<_>>();
    let count = inline_ranges
        .iter()
        .try_fold(0_usize, |count, ranges| count.checked_add(ranges.len()));
    let Some(count) = count else {
        return errors::syntax::too_many_markdown_inline_ranges()
            .path(path)
            .inline_ranges_max(bounds.inline_ranges_max)
            .observed(usize::MAX)
            .fail();
    };
    if count > bounds.inline_ranges_max {
        return errors::syntax::too_many_markdown_inline_ranges()
            .path(path)
            .inline_ranges_max(bounds.inline_ranges_max)
            .observed(count)
            .fail();
    }
    Ok((inline_syntax_elements, inline_ranges))
}

fn parse_inline_trees(
    source: SyntaxSource<'_>,
    language: &tree_sitter::Language,
    inline_syntax_elements: Vec<&BoundedElement<'_>>,
    inline_ranges: Vec<Vec<Range>>,
    callback_budget: &mut ProgressBudget,
) -> Result<Vec<InlineTreeFact>, RiftError> {
    let mut parser = Parser::new();
    parser.set_language(language).map_err(|_| {
        errors::syntax::incompatible_grammar()
            .grammar_abi_version(language.abi_version())
            .runtime_abi_min(tree_sitter::MIN_COMPATIBLE_LANGUAGE_VERSION)
            .runtime_abi_max(tree_sitter::LANGUAGE_VERSION)
            .error()
    })?;
    let mut inline = Vec::with_capacity(inline_syntax_elements.len());
    for (syntax_element, ranges) in inline_syntax_elements.into_iter().zip(inline_ranges) {
        let Some(tree) = parse_inline_tree(source, &mut parser, &ranges, callback_budget)? else {
            continue;
        };
        inline.push(InlineTreeFact {
            parent_id: syntax_element.syntax_element.id(),
            ranges,
            tree,
            base_depth: syntax_element.depth,
        });
    }
    Ok(inline)
}

fn parse_inline_tree(
    source: SyntaxSource<'_>,
    parser: &mut Parser,
    ranges: &[Range],
    callback_budget: &mut ProgressBudget,
) -> Result<Option<Tree>, RiftError> {
    if ranges.is_empty() {
        return Ok(None);
    }
    parser.set_included_ranges(ranges).map_err(|_| {
        errors::syntax::invalid_markdown_ranges()
            .path(source.path)
            .error()
    })?;
    let limits = callback_budget.limits;
    let mut input = |byte: usize, _point: Point| crate::held_tree::input(source.text, byte, limits);
    let tree = {
        let mut progress = |_: &ParseState| callback_budget.call();
        parser.parse_with_options(
            &mut input,
            None,
            Some(ParseOptions::new().progress_callback(&mut progress)),
        )
    };
    tree.map(Some).ok_or_else(|| {
        callback_budget
            .exhausted_error(source.path)
            .unwrap_or_else(|| errors::syntax::parse_cancelled().path(source.path).error())
    })
}

fn check_combined_syntax_element_bound(
    path: &ProjectPath,
    limits: SyntaxLimits,
    mut syntax_element_count: usize,
    inline: &[InlineTreeFact],
) -> Result<(), RiftError> {
    for tree in inline {
        let syntax_elements = bounded_tree_syntax_elements(
            tree.tree.root_node(),
            tree.base_depth,
            path,
            ElementBound::after(limits, syntax_element_count),
            limits.syntax_depth_max(),
        )?;
        syntax_element_count = syntax_element_count.saturating_add(syntax_elements.len());
    }
    Ok(())
}

/// Builds Markdown facts against symbols after their qualified names are disambiguated.
pub(crate) fn extract_markdown_facts(
    source: SyntaxSource<'_>,
    trees: &MarkdownTrees,
    syntax: &SyntaxDocument,
    limits: SyntaxLimits,
) -> Result<MarkdownFacts, RiftError> {
    let block_language: tree_sitter::Language = tree_sitter_md::LANGUAGE.into();
    let inline_language: tree_sitter::Language = tree_sitter_md::INLINE_LANGUAGE.into();
    let kinds = markdown_fact_kinds(&block_language, &inline_language);
    let block_facts = extract_block_facts(source, trees, syntax, limits, kinds)?;
    let authored_facts = extract_authored_facts(
        source,
        trees,
        limits,
        kinds,
        &block_facts.syntax_element_blocks,
    )?;
    let mut links = authored_facts.links;
    let mut reference_candidates = authored_facts.reference_candidates;
    let mut error_ranges = authored_facts.error_ranges;
    let block_root = trees.block.root_node();
    if block_root.has_error() && error_ranges.is_empty() {
        error_ranges.push(ByteRange {
            start: 0,
            end: u64::try_from(source.text.len()).unwrap_or(u64::MAX),
        });
    }
    let error_ranges = sorted_unique_ranges(error_ranges);
    let errors = ErrorRangeIndex::new(&error_ranges);
    let mut blocks = block_facts.blocks;
    blocks.retain(|block| !errors.overlaps(block.range));
    let block_ranges: HashSet<ByteRange> = blocks.iter().map(|block| block.range).collect();
    links.retain(|link| block_ranges.contains(&link.block_range));
    reference_candidates.retain(|candidate| block_ranges.contains(&candidate.block_range));
    blocks.sort_by_key(|block| (block.range.start, block.range.end, block.structure as u8));
    links.sort_by_key(|link| (link.range.start, link.range.end, link.kind as u8));
    reference_candidates.sort_by_key(|candidate| (candidate.range.start, candidate.range.end));
    Ok(MarkdownFacts {
        blocks,
        headings: block_facts.headings,
        links,
        reference_candidates,
        error_ranges,
        omitted_ranges: Vec::new(),
    })
}

struct MarkdownBlockExtraction {
    blocks: Vec<MarkdownBlockFact>,
    headings: Vec<MarkdownHeadingFact>,
    syntax_element_blocks: HashMap<usize, ByteRange>,
}

fn extract_block_facts(
    source: SyntaxSource<'_>,
    trees: &MarkdownTrees,
    syntax: &SyntaxDocument,
    limits: SyntaxLimits,
    kinds: &MarkdownFactKinds,
) -> Result<MarkdownBlockExtraction, RiftError> {
    let block_syntax_elements = bounded_tree_syntax_elements(
        trees.block.root_node(),
        0,
        source.path,
        ElementBound::whole(limits),
        limits.syntax_depth_max(),
    )?;
    let line_starts = rift_core::line::line_starts(source.text);
    let mut headings = Vec::new();
    let mut heading_for_syntax_element = HashMap::new();
    let mut blocks = Vec::new();
    let mut syntax_element_blocks = HashMap::with_capacity(block_syntax_elements.len());
    let heading_symbols = heading_symbols_by_start(syntax);
    // `bounded_tree_syntax_elements` already checked this tree's syntax element and depth limits.
    let mut stack = vec![(
        trees.block.root_node(),
        None::<Node<'_>>,
        None::<usize>,
        None::<ByteRange>,
    )];
    let mut cursor = trees.block.walk();
    while let Some((syntax_element, parent, inherited_heading, inherited_block)) = stack.pop() {
        let mut child_heading = inherited_heading;
        if syntax_element.kind_id() == kinds.section {
            if let Some(declared) =
                declaring_heading(syntax_element, kinds.atx_heading, kinds.setext_heading)
                && let Some(index) = add_heading(
                    declared,
                    inherited_heading,
                    source.text,
                    &heading_symbols,
                    &mut headings,
                )?
            {
                heading_for_syntax_element.insert(declared.id(), index);
                child_heading = Some(index);
            }
        } else if syntax_element.kind_id() == kinds.setext_heading
            && !declares_its_section(
                syntax_element,
                parent,
                kinds.atx_heading,
                kinds.setext_heading,
            )
            && let Some(index) = add_heading(
                syntax_element,
                inherited_heading,
                source.text,
                &heading_symbols,
                &mut headings,
            )?
        {
            heading_for_syntax_element.insert(syntax_element.id(), index);
        }

        let mut current_block = inherited_block;
        if let Some(structure) = block_structure(syntax_element.kind_id(), kinds) {
            let range = extract::byte_range(syntax_element)?;
            current_block = Some(range);
            let heading = if structure == MarkdownBlockStructure::Heading {
                heading_for_syntax_element
                    .get(&syntax_element.id())
                    .copied()
                    .or(inherited_heading)
            } else {
                inherited_heading
            };
            let code_language = block_is_code(syntax_element.kind_id(), kinds)
                .then(|| code_language(syntax_element, source.text, kinds.info_string))
                .flatten();
            blocks.push(MarkdownBlockFact {
                range,
                line: rift_core::line::line_of(&line_starts, range.start),
                kind: if block_is_code(syntax_element.kind_id(), kinds) {
                    MarkdownBlockKind::Code
                } else {
                    MarkdownBlockKind::Prose
                },
                structure,
                heading,
                code_language,
            });
        }
        if let Some(block_range) = current_block {
            syntax_element_blocks.insert(syntax_element.id(), block_range);
        }

        extract::push_named_children(&mut stack, &mut cursor, syntax_element, |child| {
            (child, Some(syntax_element), child_heading, current_block)
        });
    }

    Ok(MarkdownBlockExtraction {
        blocks,
        headings,
        syntax_element_blocks,
    })
}

struct MarkdownAuthoredExtraction {
    links: Vec<MarkdownLinkFact>,
    reference_candidates: Vec<MarkdownReferenceCandidate>,
    error_ranges: Vec<ByteRange>,
}

fn extract_authored_facts(
    source: SyntaxSource<'_>,
    trees: &MarkdownTrees,
    limits: SyntaxLimits,
    kinds: &MarkdownFactKinds,
    syntax_element_blocks: &HashMap<usize, ByteRange>,
) -> Result<MarkdownAuthoredExtraction, RiftError> {
    let mut links = Vec::new();
    let mut reference_candidates = Vec::new();
    let mut error_ranges = tree_error_ranges(trees.block.root_node())?;
    for inline_tree in &trees.inline {
        let block_range = syntax_element_blocks.get(&inline_tree.parent_id).copied();
        let Some(block_range) = block_range else {
            continue;
        };
        let root = inline_tree.tree.root_node();
        let error_count_before = error_ranges.len();
        append_tree_errors(root, &mut error_ranges)?;
        if root.has_error() && error_ranges.len() == error_count_before {
            for range in &inline_tree.ranges {
                error_ranges.push(ByteRange {
                    start: u64::try_from(range.start_byte).unwrap_or(u64::MAX),
                    end: u64::try_from(range.end_byte).unwrap_or(u64::MAX),
                });
            }
        }
        let inline_syntax_elements = bounded_tree_syntax_elements(
            root,
            inline_tree.base_depth,
            source.path,
            ElementBound::whole(limits),
            limits.syntax_depth_max(),
        )?;
        for (index, entry) in inline_syntax_elements.iter().enumerate() {
            if entry.syntax_element.kind_id() == kinds.code_span {
                let range =
                    code_span_content_range(entry.syntax_element, kinds.code_span_delimiter)?;
                if range.start < range.end {
                    reference_candidates.push(MarkdownReferenceCandidate { block_range, range });
                }
            }
            let inline = InlineElement {
                syntax_elements: &inline_syntax_elements,
                index,
            };
            collect_inline_link(inline, block_range, source.text, kinds, &mut links)?;
        }
    }
    collect_block_links(trees.block.root_node(), source.text, kinds, &mut links)?;
    Ok(MarkdownAuthoredExtraction {
        links,
        reference_candidates,
        error_ranges,
    })
}

#[derive(Debug, Clone, Copy)]
struct ProgressBudget {
    limits: SyntaxLimits,
    callbacks_max: usize,
    callbacks: usize,
    exhausted: bool,
}

impl ProgressBudget {
    const fn new(callbacks_max: usize, limits: SyntaxLimits) -> Self {
        Self {
            limits,
            callbacks_max,
            callbacks: 0,
            exhausted: false,
        }
    }

    fn call(&mut self) -> ControlFlow<()> {
        if self.callbacks == self.callbacks_max {
            self.exhausted = true;
            return ControlFlow::Break(());
        }
        self.callbacks += 1;
        ControlFlow::Continue(())
    }

    fn exhausted_error(self, path: &ProjectPath) -> Option<RiftError> {
        self.exhausted.then(|| {
            errors::syntax::markdown_progress_exceeded()
                .path(path)
                .progress_callbacks_max(self.callbacks_max)
                .error()
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct BoundedElement<'tree> {
    syntax_element: Node<'tree>,
    depth: usize,
    /// The parent's index among the walk's syntax elements; `None` for the root.
    parent: Option<usize>,
}

/// One syntax element of a bounded walk, with the walk's syntax elements its ancestors are read from.
#[derive(Debug, Clone, Copy)]
struct InlineElement<'walk, 'tree> {
    syntax_elements: &'walk [BoundedElement<'tree>],
    index: usize,
}

impl<'tree> InlineElement<'_, 'tree> {
    fn syntax_element(self) -> Node<'tree> {
        self.syntax_elements[self.index].syntax_element
    }

    /// The nearest ancestor whose kind is one of `kinds`, stepping through the
    /// parents the bounded walk recorded.
    fn nearest_ancestor(self, kinds: &[u16]) -> Option<Node<'tree>> {
        let mut current = self.syntax_elements[self.index].parent;
        while let Some(index) = current {
            let ancestor = self.syntax_elements[index];
            if kinds.contains(&ancestor.syntax_element.kind_id()) {
                return Some(ancestor.syntax_element);
            }
            current = ancestor.parent;
        }
        None
    }
}

#[derive(Debug)]
struct MarkdownFactKinds {
    section: u16,
    atx_heading: u16,
    setext_heading: u16,
    paragraph: u16,
    list: u16,
    pipe_table: u16,
    block_quote: u16,
    fenced_code_block: u16,
    indented_code_block: u16,
    link_reference_definition: u16,
    inline: u16,
    pipe_table_cell: u16,
    block_continuation: u16,
    info_string: u16,
    link_destination: u16,
    block_link_destination: u16,
    inline_link: u16,
    image: u16,
    full_reference_link: u16,
    collapsed_reference_link: u16,
    shortcut_link: u16,
    link_label: u16,
    link_text: u16,
    code_span: u16,
    code_span_delimiter: u16,
}

fn markdown_fact_kinds(
    block_language: &tree_sitter::Language,
    inline_language: &tree_sitter::Language,
) -> &'static MarkdownFactKinds {
    static KINDS: std::sync::OnceLock<MarkdownFactKinds> = std::sync::OnceLock::new();
    KINDS.get_or_init(|| MarkdownFactKinds {
        section: required_kind(block_language, "section"),
        atx_heading: required_kind(block_language, "atx_heading"),
        setext_heading: required_kind(block_language, "setext_heading"),
        paragraph: required_kind(block_language, "paragraph"),
        list: required_kind(block_language, "list"),
        pipe_table: required_kind(block_language, "pipe_table"),
        block_quote: required_kind(block_language, "block_quote"),
        fenced_code_block: required_kind(block_language, "fenced_code_block"),
        indented_code_block: required_kind(block_language, "indented_code_block"),
        link_reference_definition: required_kind(block_language, "link_reference_definition"),
        inline: required_kind(block_language, "inline"),
        pipe_table_cell: required_kind(block_language, "pipe_table_cell"),
        block_continuation: required_kind(block_language, "block_continuation"),
        info_string: required_kind(block_language, "info_string"),
        link_destination: required_kind(inline_language, "link_destination"),
        block_link_destination: required_kind(block_language, "link_destination"),
        inline_link: required_kind(inline_language, "inline_link"),
        image: required_kind(inline_language, "image"),
        full_reference_link: required_kind(inline_language, "full_reference_link"),
        collapsed_reference_link: required_kind(inline_language, "collapsed_reference_link"),
        shortcut_link: required_kind(inline_language, "shortcut_link"),
        link_label: required_kind(inline_language, "link_label"),
        link_text: required_kind(inline_language, "link_text"),
        code_span: required_kind(inline_language, "code_span"),
        code_span_delimiter: required_kind(inline_language, "code_span_delimiter"),
    })
}

fn required_kind(language: &tree_sitter::Language, kind: &str) -> u16 {
    let id = language.id_for_node_kind(kind, true);
    assert!(id != 0, "pinned Markdown grammar must define kind={kind}");
    id
}

/// The syntax elements one bounded walk may take, and the configured bound its refusal
/// names.
#[derive(Debug, Clone, Copy)]
struct ElementBound {
    /// Syntax elements this walk may take: the configured bound less the syntax elements earlier
    /// trees of the same source already took.
    remaining: usize,
    limits: SyntaxLimits,
}

impl ElementBound {
    fn whole(limits: SyntaxLimits) -> Self {
        Self::after(limits, 0)
    }

    fn after(limits: SyntaxLimits, taken: usize) -> Self {
        Self {
            remaining: limits.syntax_elements_max().saturating_sub(taken),
            limits,
        }
    }
}

fn bounded_tree_syntax_elements<'tree>(
    root: Node<'tree>,
    base_depth: usize,
    path: &ProjectPath,
    bound: ElementBound,
    depth_max: usize,
) -> Result<Vec<BoundedElement<'tree>>, RiftError> {
    let mut result = Vec::new();
    let mut pending = vec![(root, base_depth, None)];
    let mut cursor = root.walk();
    while let Some((syntax_element, depth, parent)) = pending.pop() {
        if depth > depth_max && !bound.limits.by_part() {
            return errors::syntax::too_deep()
                .path(path)
                .syntax_depth_max(depth_max)
                .fail();
        }
        if result.len() == bound.remaining && !bound.limits.by_part() {
            return errors::syntax::too_many_syntax_elements()
                .path(path)
                .syntax_elements_max(bound.limits.syntax_elements_max())
                .fail();
        }
        let index = result.len();
        result.push(BoundedElement {
            syntax_element,
            depth,
            parent,
        });
        if result.len() + pending.len() + syntax_element.named_child_count() > bound.remaining
            && !bound.limits.by_part()
        {
            return errors::syntax::too_many_syntax_elements()
                .path(path)
                .syntax_elements_max(bound.limits.syntax_elements_max())
                .fail();
        }
        extract::push_named_children(&mut pending, &mut cursor, syntax_element, |child| {
            (child, depth + 1, Some(index))
        });
    }
    Ok(result)
}

fn inline_parse_ranges(syntax_element: Node<'_>, block_continuation: u16) -> Vec<Range> {
    let mut ranges = Vec::new();
    let mut start_byte = syntax_element.start_byte();
    let mut start_point = syntax_element.start_position();
    let mut cursor = syntax_element.walk();
    for child in syntax_element.named_children(&mut cursor) {
        if child.kind_id() != block_continuation {
            continue;
        }
        let child_range = child.range();
        if start_byte < child_range.start_byte {
            ranges.push(Range {
                start_byte,
                start_point,
                end_byte: child_range.start_byte,
                end_point: child_range.start_point,
            });
        }
        start_byte = child_range.end_byte;
        start_point = child_range.end_point;
    }
    let end_byte = syntax_element.end_byte();
    if start_byte < end_byte {
        ranges.push(Range {
            start_byte,
            start_point,
            end_byte,
            end_point: syntax_element.end_position(),
        });
    }
    ranges
}

fn declaring_heading(section: Node<'_>, atx_heading: u16, setext_heading: u16) -> Option<Node<'_>> {
    let first = section.named_child(0)?;
    (first.kind_id() == atx_heading || first.kind_id() == setext_heading).then_some(first)
}

/// Whether `syntax element` is the heading its parent section declares; the block walk
/// hands over the parent it already holds.
fn declares_its_section(
    syntax_element: Node<'_>,
    parent: Option<Node<'_>>,
    atx_heading: u16,
    setext_heading: u16,
) -> bool {
    parent
        .and_then(|parent| declaring_heading(parent, atx_heading, setext_heading))
        .is_some_and(|heading| heading.id() == syntax_element.id())
}

/// Each heading symbol's index, by the byte offset it starts at; the first
/// heading symbol wins where two start at one offset.
///
/// Every heading the block walk meets looks its symbol up here, so the
/// symbols are read once instead of once per heading.
fn heading_symbols_by_start(syntax: &SyntaxDocument) -> HashMap<u64, usize> {
    let mut by_start = HashMap::new();
    for (index, symbol) in syntax.symbols().iter().enumerate() {
        if symbol.kind == super::HEADING_KIND_WORD {
            by_start.entry(symbol.range.start).or_insert(index);
        }
    }
    by_start
}

fn add_heading(
    syntax_element: Node<'_>,
    parent: Option<usize>,
    source: &str,
    heading_symbols: &HashMap<u64, usize>,
    headings: &mut Vec<MarkdownHeadingFact>,
) -> Result<Option<usize>, RiftError> {
    let range = extract::byte_range(syntax_element)?;
    let Some(&symbol_index) = heading_symbols.get(&range.start) else {
        return Ok(None);
    };
    let level = heading_level(syntax_element, source);
    let index = headings.len();
    headings.push(MarkdownHeadingFact {
        symbol_index,
        range,
        level,
        parent: shallower_ancestor(headings, parent, level),
    });
    Ok(Some(index))
}

/// The nearest heading on `parent`'s path whose level is above `level`.
///
/// A setext heading never closes its section, so a later setext heading inside that section
/// can sit at the section heading's level or above it. Its path starts at the nearest shallower
/// heading instead, which keeps levels strictly increasing along every heading path. Each step
/// moves to an earlier heading, so the walk visits at most `headings.len()` entries.
fn shallower_ancestor(
    headings: &[MarkdownHeadingFact],
    parent: Option<usize>,
    level: u8,
) -> Option<usize> {
    let mut current = parent;
    while let Some(index) = current {
        let heading = headings.get(index)?;
        if heading.level < level {
            return Some(index);
        }
        current = heading.parent;
    }
    None
}

fn heading_level(syntax_element: Node<'_>, source: &str) -> u8 {
    let Ok(range) = extract::byte_range(syntax_element) else {
        return 1;
    };
    let start = usize::try_from(range.start)
        .unwrap_or(source.len())
        .min(source.len());
    let end = usize::try_from(range.end)
        .unwrap_or(source.len())
        .min(source.len());
    let text = &source[start..end];
    if syntax_element.kind() == "atx_heading" {
        return u8::try_from(
            text.bytes()
                .take_while(|byte| *byte == b'#')
                .count()
                .clamp(1, 6),
        )
        .expect("heading level fits in u8");
    }
    let underline = text.split_inclusive('\n').nth(1).unwrap_or("").trim();
    if underline.starts_with('=') { 1 } else { 2 }
}

fn block_structure(
    syntax_element_kind: u16,
    kinds: &MarkdownFactKinds,
) -> Option<MarkdownBlockStructure> {
    if syntax_element_kind == kinds.atx_heading || syntax_element_kind == kinds.setext_heading {
        Some(MarkdownBlockStructure::Heading)
    } else if syntax_element_kind == kinds.paragraph {
        Some(MarkdownBlockStructure::Paragraph)
    } else if syntax_element_kind == kinds.list {
        Some(MarkdownBlockStructure::List)
    } else if syntax_element_kind == kinds.pipe_table {
        Some(MarkdownBlockStructure::Table)
    } else if syntax_element_kind == kinds.block_quote {
        Some(MarkdownBlockStructure::BlockQuote)
    } else if syntax_element_kind == kinds.fenced_code_block
        || syntax_element_kind == kinds.indented_code_block
    {
        Some(MarkdownBlockStructure::Code)
    } else if syntax_element_kind == kinds.link_reference_definition {
        Some(MarkdownBlockStructure::LinkDefinition)
    } else {
        None
    }
}

fn block_is_code(syntax_element_kind: u16, kinds: &MarkdownFactKinds) -> bool {
    syntax_element_kind == kinds.fenced_code_block
        || syntax_element_kind == kinds.indented_code_block
}

fn code_language(syntax_element: Node<'_>, source: &str, info_string_kind: u16) -> Option<String> {
    let mut pending = vec![syntax_element];
    let mut cursor = syntax_element.walk();
    while let Some(current) = pending.pop() {
        if current.kind_id() == info_string_kind {
            let start = current.start_byte();
            let end = current.end_byte();
            let info = source.get(start..end)?.trim();
            return info.split_whitespace().next().map(str::to_owned);
        }
        extract::push_named_children(&mut pending, &mut cursor, current, |child| child);
    }
    None
}

fn collect_inline_link(
    inline: InlineElement<'_, '_>,
    block_range: ByteRange,
    source: &str,
    kinds: &MarkdownFactKinds,
    links: &mut Vec<MarkdownLinkFact>,
) -> Result<(), RiftError> {
    let syntax_element = inline.syntax_element();
    let kind = syntax_element.kind_id();
    if kind == kinds.link_destination {
        let parent_link = inline.nearest_ancestor(&[kinds.inline_link, kinds.image]);
        let Some(parent_link) = parent_link else {
            return Ok(());
        };
        let range = extract::byte_range(parent_link)?;
        let destination_range = extract::byte_range(syntax_element)?;
        links.push(MarkdownLinkFact {
            kind: MarkdownLinkKind::Authored,
            block_range,
            range,
            destination_range: Some(destination_range),
            fragment_range: fragment_range(source, destination_range),
            label_range: child_range(parent_link, kinds.link_text)?,
        });
    } else if kind == kinds.full_reference_link
        || kind == kinds.collapsed_reference_link
        || kind == kinds.shortcut_link
    {
        links.push(MarkdownLinkFact {
            kind: MarkdownLinkKind::ReferenceUse,
            block_range,
            range: extract::byte_range(syntax_element)?,
            destination_range: None,
            fragment_range: None,
            label_range: child_range(syntax_element, kinds.link_label)?
                .or(child_range(syntax_element, kinds.link_text)?),
        });
    }
    Ok(())
}

fn collect_block_links(
    root: Node<'_>,
    source: &str,
    kinds: &MarkdownFactKinds,
    links: &mut Vec<MarkdownLinkFact>,
) -> Result<(), RiftError> {
    let mut pending = vec![root];
    let mut cursor = root.walk();
    while let Some(syntax_element) = pending.pop() {
        if syntax_element.kind_id() == kinds.link_reference_definition {
            let range = extract::byte_range(syntax_element)?;
            let destination = child_syntax_element(syntax_element, kinds.block_link_destination);
            let label = child_syntax_element(syntax_element, kinds.link_label);
            let destination_range = destination.map(extract::byte_range).transpose()?;
            links.push(MarkdownLinkFact {
                kind: MarkdownLinkKind::ReferenceDefinition,
                block_range: range,
                range,
                destination_range,
                fragment_range: destination_range.and_then(|target| fragment_range(source, target)),
                label_range: label.map(extract::byte_range).transpose()?,
            });
        }
        extract::push_named_children(&mut pending, &mut cursor, syntax_element, |child| child);
    }
    Ok(())
}

fn child_syntax_element(syntax_element: Node<'_>, kind: u16) -> Option<Node<'_>> {
    let mut cursor = syntax_element.walk();
    syntax_element
        .children(&mut cursor)
        .find(|child| child.kind_id() == kind)
}

fn child_range(syntax_element: Node<'_>, kind: u16) -> Result<Option<ByteRange>, RiftError> {
    child_syntax_element(syntax_element, kind)
        .map(extract::byte_range)
        .transpose()
}

fn fragment_range(source: &str, destination: ByteRange) -> Option<ByteRange> {
    let start = usize::try_from(destination.start).ok()?;
    let end = usize::try_from(destination.end).ok()?;
    let text = source.get(start..end)?;
    let fragment = text.find('#')? + 1;
    let tail = text[fragment..]
        .strip_suffix('>')
        .map_or(text.len(), |rest| rest.len() + fragment);
    Some(ByteRange {
        start: destination
            .start
            .saturating_add(u64::try_from(fragment).ok()?),
        end: destination.start.saturating_add(u64::try_from(tail).ok()?),
    })
}

fn code_span_content_range(
    syntax_element: Node<'_>,
    delimiter_kind: u16,
) -> Result<ByteRange, RiftError> {
    let mut first = None;
    let mut last = None;
    let mut cursor = syntax_element.walk();
    for child in syntax_element.children(&mut cursor) {
        if child.kind_id() == delimiter_kind {
            let range = extract::byte_range(child)?;
            first.get_or_insert(range);
            last = Some(range);
        }
    }
    let full = extract::byte_range(syntax_element)?;
    let Some((first, last)) = first.zip(last) else {
        return Ok(full);
    };
    Ok(ByteRange {
        start: first.end,
        end: last.start.max(first.end),
    })
}

fn tree_error_ranges(root: Node<'_>) -> Result<Vec<ByteRange>, RiftError> {
    let mut ranges = Vec::new();
    append_tree_errors(root, &mut ranges)?;
    Ok(ranges)
}

fn append_tree_errors(root: Node<'_>, ranges: &mut Vec<ByteRange>) -> Result<(), RiftError> {
    let mut pending = vec![root];
    let mut cursor = root.walk();
    while let Some(syntax_element) = pending.pop() {
        if syntax_element.is_error() || syntax_element.is_missing() {
            ranges.push(extract::byte_range(syntax_element)?);
        }
        extract::push_named_children(&mut pending, &mut cursor, syntax_element, |child| child);
    }
    Ok(())
}

fn mdx_block_is_omitted(
    block: &MarkdownBlockFact,
    source: &str,
    code_candidates: &[MarkdownReferenceCandidate],
) -> bool {
    if block.kind == MarkdownBlockKind::Code {
        return false;
    }
    let Ok(start) = usize::try_from(block.range.start) else {
        return true;
    };
    let Ok(end) = usize::try_from(block.range.end) else {
        return true;
    };
    let Some(text) = source.get(start..end) else {
        return true;
    };
    let mut cursor = 0_usize;
    for code in code_candidates
        .iter()
        .filter(|candidate| candidate.block_range == block.range)
    {
        let code_start = usize::try_from(code.range.start)
            .unwrap_or(end)
            .saturating_sub(start);
        let code_end = usize::try_from(code.range.end)
            .unwrap_or(end)
            .saturating_sub(start);
        if text
            .get(cursor..code_start.min(text.len()))
            .is_some_and(contains_mdx_marker)
        {
            return true;
        }
        cursor = cursor.max(code_end.min(text.len()));
    }
    if text.get(cursor..).is_some_and(contains_mdx_marker) {
        return true;
    }
    matches!(text.split_whitespace().next(), Some("import" | "export"))
}

fn contains_mdx_marker(text: &str) -> bool {
    text.bytes()
        .any(|byte| matches!(byte, b'{' | b'}' | b'<' | b'>'))
}

fn nearest_kept_heading(
    mut heading: Option<usize>,
    omitted: &[bool],
    headings: &[MarkdownHeadingFact],
) -> Option<usize> {
    while let Some(index) = heading {
        if !omitted.get(index).copied().unwrap_or(true) {
            return Some(index);
        }
        heading = headings.get(index).and_then(|item| item.parent);
    }
    None
}

/// The error ranges of one source, prepared so each block's overlap check is a
/// binary search instead of a scan over every error range.
///
/// A non-empty block overlaps a non-empty error range it shares a byte with,
/// and an empty error range whose position lies within the block, both ends
/// included: a zero-width missing syntax element at a block's edge still marks it. An
/// empty block overlaps every error range whose ends enclose its position,
/// both ends included.
#[derive(Debug)]
struct ErrorRangeIndex {
    /// The non-empty error ranges' starts, ascending, each beside the largest
    /// end among that range and every range before it.
    spans: Vec<(u64, u64)>,
    /// The empty error ranges' positions, ascending.
    points: Vec<u64>,
}

impl ErrorRangeIndex {
    /// Indexes `error_ranges`, sorted by start as `sorted_unique_ranges`
    /// leaves them.
    fn new(error_ranges: &[ByteRange]) -> Self {
        let mut spans = Vec::new();
        let mut points = Vec::new();
        let mut end_max = 0;
        for range in error_ranges {
            if range.start == range.end {
                points.push(range.start);
            } else {
                end_max = end_max.max(range.end);
                spans.push((range.start, end_max));
            }
        }
        Self { spans, points }
    }

    /// Whether `range` overlaps any indexed error range.
    fn overlaps(&self, range: ByteRange) -> bool {
        if range.start == range.end {
            return self.encloses(range.start);
        }
        self.span_overlaps(range) || self.point_within(range)
    }

    /// Whether a non-empty error range starts before `range` ends and ends
    /// after it starts.
    fn span_overlaps(&self, range: ByteRange) -> bool {
        let starting_before_end = self.spans.partition_point(|(start, _)| *start < range.end);
        starting_before_end
            .checked_sub(1)
            .is_some_and(|last| self.spans[last].1 > range.start)
    }

    /// Whether an empty error range lies within `range`, both ends included.
    fn point_within(&self, range: ByteRange) -> bool {
        let first = self.points.partition_point(|point| *point < range.start);
        self.points
            .get(first)
            .is_some_and(|point| *point <= range.end)
    }

    /// Whether an error range's ends enclose `position`, both ends included.
    fn encloses(&self, position: u64) -> bool {
        let starting_by_position = self.spans.partition_point(|(start, _)| *start <= position);
        let in_span = starting_by_position
            .checked_sub(1)
            .is_some_and(|last| self.spans[last].1 >= position);
        in_span || self.points.binary_search(&position).is_ok()
    }
}

fn sorted_unique_ranges(mut ranges: Vec<ByteRange>) -> Vec<ByteRange> {
    ranges.sort();
    ranges.dedup();
    ranges
}

impl MarkdownFacts {
    /// Validates and restores complete Markdown facts for the supplied declarations.
    ///
    /// Collections fit the syntax element bound. Parent indices must precede children;
    /// ranges and references must address the supplied UTF-8 source and declarations.
    ///
    /// # Errors
    ///
    /// Returns [`rift_error::RiftError`] for invalid structure or exceeded bounds.
    pub fn from_parts(
        source: &str,
        symbols: &[crate::SyntaxSymbol],
        limits: crate::SyntaxLimits,
        parts: crate::MarkdownFactsParts,
    ) -> Result<Self, rift_error::RiftError> {
        crate::restore::validate_markdown(source, symbols, limits, parts.view())?;
        Ok(Self {
            blocks: parts.blocks,
            headings: parts.headings,
            links: parts.links,
            reference_candidates: parts.reference_candidates,
            error_ranges: parts.error_ranges,
            omitted_ranges: parts.omitted_ranges,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::SyntaxProvider;
    use rift_error::errors;

    #[test]
    fn inline_parser_handles_empty_invalid_and_exhausted_ranges() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::inline_parser_handles_empty_invalid_and_exhausted_ranges"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let text = "word ".repeat(20_000);
        let path = ProjectPath::new("docs/facts.md").expect("valid path");
        let source = SyntaxSource {
            path: &path,
            text: &text,
            identity: Some(&fixture_file_key_1),
        };
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_md::INLINE_LANGUAGE.into())
            .expect("pinned grammar");
        assert!(
            parse_inline_tree(
                source,
                &mut parser,
                &[],
                &mut ProgressBudget::new(0, SyntaxLimits::DEFAULT)
            )
            .expect("empty ranges need no parse")
            .is_none()
        );
        let range = Range {
            start_byte: 0,
            end_byte: text.len(),
            start_point: Point::new(0, 0),
            end_point: Point::new(0, text.len()),
        };
        let invalid = parse_inline_tree(
            source,
            &mut parser,
            &[range, range],
            &mut ProgressBudget::new(10, SyntaxLimits::DEFAULT),
        )
        .expect_err("overlapping ranges refused");
        assert_eq!(
            invalid.slug(),
            rift_error::errors::syntax::invalid_markdown_ranges::SLUG
        );
        assert_eq!(
            invalid.context().collect::<Vec<_>>(),
            vec![("path", "docs/facts.md".to_owned())]
        );
        let exhausted = parse_inline_tree(
            source,
            &mut parser,
            &[range],
            &mut ProgressBudget::new(0, SyntaxLimits::DEFAULT),
        )
        .expect_err("inline parse exceeds shared callback bound");
        assert_eq!(
            exhausted.slug(),
            rift_error::errors::syntax::markdown_progress_exceeded::SLUG
        );
        assert_eq!(
            exhausted.context().collect::<Vec<_>>(),
            vec![
                ("path", "docs/facts.md".to_owned()),
                ("progress_callbacks_max", "0".to_owned())
            ]
        );
        assert_eq!(
            exhausted.slug(),
            errors::syntax::markdown_progress_exceeded::SLUG
        );
    }

    #[test]
    fn later_setext_heading_paths_keep_levels_strictly_increasing() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::later_setext_heading_paths_keep_levels_strictly_increasing"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let text = "About\n=====\n\nOne.\n\nPolicy\n======\n\nTwo.\n\nDetails\n-------\n\nThree.\n";
        let path = ProjectPath::new("AUTHORS.md").expect("valid fixture path");
        let document = crate::markdown::MarkdownSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("setext Markdown parses");
        let facts = document.markdown_facts().expect("Markdown facts");
        let levels = (0..facts.headings().len())
            .map(|index| {
                facts
                    .heading_path(Some(index))
                    .iter()
                    .map(|heading| heading.level)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();

        assert_eq!(levels, [vec![1], vec![1], vec![1, 2]]);
    }

    #[test]
    fn block_error_without_named_range_omits_the_full_source() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::block_error_without_named_range_omits_the_full_source"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let text = "# [";
        let path = ProjectPath::new("docs/malformed.md").expect("valid fixture path");
        let document = crate::markdown::MarkdownSyntaxProvider::default()
            .analyze(
                SyntaxSource {
                    path: &path,
                    text,
                    identity: Some(&fixture_file_key_1),
                },
                SyntaxLimits::default(),
            )
            .expect("malformed Markdown still yields facts");
        let facts = document.markdown_facts().expect("Markdown facts");

        assert!(document.has_errors());
        assert!(facts.blocks().is_empty());
        assert_eq!(
            facts.error_ranges(),
            &[ByteRange {
                start: 0,
                end: u64::try_from(text.len()).expect("fixture length fits u64"),
            }]
        );
    }

    #[test]
    fn empty_tree_still_counts_toward_syntax_element_bound() {
        let path = ProjectPath::new("docs/facts.md").expect("valid path");
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_md::LANGUAGE.into())
            .expect("pinned grammar");
        let tree = parser.parse("", None).expect("empty document parses");
        let Err(error) = bounded_tree_syntax_elements(
            tree.root_node(),
            0,
            &path,
            ElementBound::after(
                SyntaxLimits::DEFAULT,
                SyntaxLimits::DEFAULT.syntax_elements_max(),
            ),
            16,
        ) else {
            panic!("root exceeds zero syntax element bound");
        };
        assert_eq!(
            error.slug(),
            rift_error::errors::syntax::too_many_syntax_elements::SLUG
        );
    }

    /// The pairwise overlap rule [`ErrorRangeIndex`] answers, checked one error
    /// range at a time: the oracle the index is compared against.
    fn ranges_overlap(left: ByteRange, right: ByteRange) -> bool {
        left.start < right.end && right.start < left.end
            || left.start == left.end && right.start <= left.start && left.start <= right.end
            || right.start == right.end && left.start <= right.start && right.start <= left.end
    }

    fn range(start: u64, end: u64) -> ByteRange {
        ByteRange { start, end }
    }

    fn overlaps_indexed(block: ByteRange, errors: &[ByteRange]) -> bool {
        ErrorRangeIndex::new(&sorted_unique_ranges(errors.to_vec())).overlaps(block)
    }

    #[test]
    fn parser_error_ranges_include_zero_width_missing_syntax_elements() {
        let containing = range(1, 5);
        assert!(overlaps_indexed(containing, &[range(3, 3)]));
        assert!(overlaps_indexed(range(1, 1), &[containing]));
        assert!(!overlaps_indexed(containing, &[range(6, 6)]));
        assert!(!overlaps_indexed(containing, &[range(5, 8)]));
    }

    #[test]
    fn error_range_index_answers_the_pairwise_rule_for_every_small_case() {
        let ranges: Vec<ByteRange> = (0..=5_u64)
            .flat_map(|start| (start..=5).map(move |end| range(start, end)))
            .collect();
        let count = ranges.len();
        let error_sets = (0..count).flat_map(|first| {
            (first..count)
                .flat_map(move |second| (second..count).map(move |third| [first, second, third]))
        });
        for set in error_sets {
            let errors = set.map(|index| ranges[index]);
            let index = ErrorRangeIndex::new(&sorted_unique_ranges(errors.to_vec()));
            for block in &ranges {
                assert_eq!(
                    index.overlaps(*block),
                    errors.iter().any(|error| ranges_overlap(*block, *error)),
                    "the index must answer the pairwise rule: block={block:?}, errors={errors:?}"
                );
            }
        }
    }

    #[test]
    fn many_error_ranges_drop_exactly_the_blocks_they_touch() {
        const BLOCKS: u64 = 20_000;
        let blocks: Vec<ByteRange> = (0..BLOCKS)
            .map(|index| range(index * 10, index * 10 + 5))
            .collect();
        let errors: Vec<ByteRange> = (0..BLOCKS)
            .filter_map(|index| match index % 4 {
                0 | 2 => Some(range(index * 10 + 1, index * 10 + 2)),
                1 => Some(range(index * 10 + 5, index * 10 + 5)),
                _ => None,
            })
            .collect();
        let index = ErrorRangeIndex::new(&sorted_unique_ranges(errors));
        let kept: Vec<u64> = blocks
            .iter()
            .filter(|block| !index.overlaps(**block))
            .map(|block| block.start / 10)
            .collect();
        let expected: Vec<u64> = (0..BLOCKS).filter(|index| index % 4 == 3).collect();
        assert_eq!(
            kept, expected,
            "a span inside a block and an empty range on its end both drop it; untouched blocks stay"
        );
    }

    #[test]
    fn inline_trees_past_the_combined_syntax_element_bound_name_the_configured_bound() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::inline_trees_past_the_combined_syntax_element_bound_name_the_configured_bound"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let text = "# Title\n\nSome *emphasis* and `code` with a [link](target).\n";
        let path = ProjectPath::new("docs/facts.md").expect("valid path");
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_md::LANGUAGE.into())
            .expect("pinned grammar");
        let block = parser.parse(text, None).expect("fixture parses");
        let block_syntax_elements = bounded_tree_syntax_elements(
            block.root_node(),
            0,
            &path,
            ElementBound::whole(SyntaxLimits::declared(1024, 1024, 16)),
            16,
        )
        .expect("the block tree fits")
        .len();
        let syntax_elements_max = block_syntax_elements + 1;
        let source = SyntaxSource {
            path: &path,
            text,
            identity: Some(&fixture_file_key_1),
        };
        let error = parse_markdown_trees(
            source,
            SyntaxLimits::declared(1024, syntax_elements_max, 16),
            MarkdownParseBounds::default(),
        )
        .expect_err("the inline trees cross the bound the block tree left");
        assert_eq!(
            error.slug(),
            rift_error::errors::syntax::too_many_syntax_elements::SLUG
        );
        let context = error.context().collect::<Vec<_>>();
        assert!(
            context
                .iter()
                .any(|(key, value)| *key == "syntax_elements_max"
                    && value == &syntax_elements_max.to_string()),
            "the refusal must name the configured bound: context={context:?}"
        );
        assert!(error.to_string().contains(&syntax_elements_max.to_string()));
    }

    #[test]
    fn inline_range_limit_is_checked_before_inline_parse() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::inline_range_limit_is_checked_before_inline_parse"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let text = "[one](target) and `Name`\n";
        let path = ProjectPath::new("docs/facts.md").expect("valid path");
        let source = SyntaxSource {
            path: &path,
            text,
            identity: Some(&fixture_file_key_1),
        };
        let error = parse_markdown_trees(
            source,
            SyntaxLimits::declared(1024, 128, 16),
            MarkdownParseBounds {
                progress_callbacks_max: MARKDOWN_PROGRESS_CALLBACKS_MAX,
                inline_ranges_max: 0,
            },
        )
        .expect_err("inline ranges exceed zero limit");
        assert_eq!(
            error.slug(),
            rift_error::errors::syntax::too_many_markdown_inline_ranges::SLUG
        );
        let context = error.context().collect::<Vec<_>>();
        assert!(context.contains(&("path", "docs/facts.md".to_owned())));
        assert!(context.contains(&("inline_ranges_max", "0".to_owned())));
        assert!(context.contains(&("observed", "1".to_owned())));
        assert!(error.to_string().contains('1'));
    }

    #[test]
    fn progress_callback_limit_is_shared_by_block_parse() {
        let fixture_file_key_1 = rift_core::FileKey::released(
            concat!(
                module_path!(),
                "::progress_callback_limit_is_shared_by_block_parse"
            )
            .to_owned(),
            "1".to_owned(),
            "source".to_owned(),
        );

        let text = "word ".repeat(20_000);
        let path = ProjectPath::new("docs/facts.md").expect("valid path");
        let source = SyntaxSource {
            path: &path,
            text: &text,
            identity: Some(&fixture_file_key_1),
        };
        let error = parse_markdown_trees(
            source,
            SyntaxLimits::declared(text.len(), 100_000, 128),
            MarkdownParseBounds {
                progress_callbacks_max: 0,
                inline_ranges_max: MARKDOWN_INLINE_RANGES_MAX,
            },
        )
        .expect_err("block parser exceeds zero callbacks");
        assert!(
            error
                .context()
                .any(|(key, value)| key == "progress_callbacks_max" && value == "0")
        );
    }
}
