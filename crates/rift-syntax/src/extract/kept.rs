//! The rows of one walk, kept so that the next edit of the source walks only what it changes.
//!
//! A walk is kept in blocks of top-level statements. An edit walks the blocks it touches again
//! and moves the rows of the others to their new places. The rows are kept as the walk collected
//! them: every pass over the whole file runs again over all of them, as after a whole walk.
//!
//! The rows of a statement depend on the statement, on the end of the file, and on what
//! [`GrammarRules::walk_context`] names. When any of that has no clear new place or value, the
//! whole file is walked.
//!
//! Rows are kept for texts without a syntax error only. The walk of a text with one follows them
//! too, and walks every statement that holds an error.

use std::ops::Range;

use get_size2::GetSize;
use rift_protocol::read::Language;
use tree_sitter::Node;

use super::moved::Bounds;
use super::{Extraction, GrammarRules, Join, Moved, Place, Visits, Walk, byte_range};
use crate::document::{ByteRange, SyntaxElement, SyntaxExportBinding, SyntaxSymbol};
use crate::failure::RiftError;
use crate::provider::SyntaxLimits;
use crate::static_analysis::{Capture, CapturedRows};
use crate::{HeldTree, SyntaxNames};

/// Blocks a walk is divided into. A file with fewer statements has one for each.
const BLOCKS: usize = 256;

/// The bytes an edit and the parse after it changed, in the text before and after the edit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Change {
    pub(crate) start: usize,
    pub(crate) old_end: usize,
    pub(crate) new_end: usize,
}

impl Change {
    /// Adds `range` of the new text. The bytes after the edit only moved.
    pub(crate) fn cover(&mut self, range: &Range<usize>) {
        self.start = self.start.min(range.start);
        let further = range.end.saturating_sub(self.new_end);
        self.new_end += further;
        self.old_end += further;
    }
}

/// The walk of a text and the change that led from it to the text parsed last.
#[derive(Debug)]
pub(crate) struct EditedWalk {
    pub(crate) change: Change,
    pub(crate) walk: KeptWalk,
}

/// What the walk of the text parsed last reads and leaves.
#[derive(Debug)]
pub(crate) struct Walks<'held> {
    pub(crate) edited: Option<EditedWalk>,
    /// The place for the walk of a text without a syntax error.
    pub(crate) kept: Option<&'held mut Option<KeptWalk>>,
    /// Whether the walk followed an earlier one.
    #[cfg(test)]
    pub(crate) followed: &'held mut bool,
}

/// What the rows of a statement depend on outside it, by value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WalkContext {
    Python(crate::python::OverloadNames),
    Rust(crate::rust::FileTraits),
    EcmaScript(crate::ecmascript::ModuleContext),
}

impl WalkContext {
    /// Whether the statements `place` keeps of `text` read the same here and in `old`.
    fn agrees(&self, old: &Self, place: Place, text: &str) -> bool {
        match (self, old) {
            (Self::Rust(new), Self::Rust(old)) => {
                place.kept(text).is_some_and(|kept| new.agree(old, kept))
            }
            (Self::EcmaScript(new), Self::EcmaScript(old)) => new.agrees(old, place, text),
            (new, old) => new == old,
        }
    }

    /// Bytes of a context that can hold a row for every statement.
    fn retained_bytes(&self) -> usize {
        match self {
            Self::EcmaScript(context) => context.retained_bytes(),
            Self::Python(_) | Self::Rust(_) => 0,
        }
    }
}

/// Most names two contexts differ in before the kept texts are not searched for them.
const CHANGED_NAMES_MAX: usize = 16;

/// Whether none of the texts `kept` holds one of the `names` that two contexts differ in. More
/// names than a search is worth decide against it.
pub(crate) fn unwritten(names: &[String], kept: [&str; 2]) -> bool {
    names.len() <= CHANGED_NAMES_MAX
        && names
            .iter()
            .all(|name| kept.iter().all(|text| !text.contains(name.as_str())))
}

/// One walk without a syntax error.
#[derive(Debug, Clone)]
pub(crate) struct KeptWalk {
    limits: SyntaxLimits,
    context: WalkContext,
    /// Places of the root and of the end of the text.
    root: Statement,
    text_end: u64,
    blocks: Blocks,
    elements: Vec<KeptElement>,
    symbols: Vec<SyntaxSymbol>,
    export_bindings: Vec<SyntaxExportBinding>,
    captured: CapturedRows,
}

impl KeptWalk {
    /// Bytes this walk holds, without the blocks, whose number is bounded.
    pub(crate) fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(self.elements.as_slice())
            + self.symbols.iter().map(GetSize::get_size).sum::<usize>()
            + std::mem::size_of_val(self.export_bindings.as_slice())
            + self.captured.retained_bytes()
            + self.context.retained_bytes()
    }
}

/// One syntax element, in less than a third of its size in a document.
#[derive(Debug, Clone, Copy)]
struct KeptElement {
    start: u32,
    end: u32,
    /// The parent's position in the walk. The root names itself.
    parent: u32,
    kind: u16,
    has_error: bool,
}

/// The kind and place of one top-level statement or of the root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Statement {
    kind: u16,
    range: ByteRange,
}

impl Statement {
    fn of(node: Node<'_>) -> Option<Self> {
        Some(Self {
            kind: node.kind_id(),
            range: byte_range(node).ok()?,
        })
    }
}

/// A run of top-level statements, up to the next block.
#[derive(Debug, Clone)]
struct Block {
    /// Position of its first statement among the statements of the file.
    first: usize,
    /// Length of every row list before its first statement.
    lengths: Vec<usize>,
}

/// The statements of one walk and the rows each block of them added.
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_field_names,
    reason = "the blocks stand beside the statements they divide"
)]
struct Blocks {
    statements: Vec<Statement>,
    blocks: Vec<Block>,
    /// Length of every row list after the root and at the end.
    root: Vec<usize>,
    end: Vec<usize>,
}

impl Blocks {
    /// Position of the first statement of `block`, or the number of statements after the last.
    fn first(&self, block: usize) -> usize {
        self.blocks
            .get(block)
            .map_or(self.statements.len(), |block| block.first)
    }

    /// Length of every row list before `block`, or at the end after the last.
    fn lengths(&self, block: usize) -> &[usize] {
        self.blocks
            .get(block)
            .map_or(&self.end, |block| &block.lengths)
    }
}

/// Divides one walk into blocks while it runs.
#[derive(Debug)]
pub(super) struct Marks<'tree> {
    /// The top-level statements to walk.
    pub(super) window: Range<usize>,
    /// Statements a block holds at least.
    size: usize,
    /// Statements in the last block.
    count: usize,
    previous: Option<Node<'tree>>,
    next: usize,
    blocks: Vec<Block>,
    pub(super) root: Vec<usize>,
    pub(super) end: Vec<usize>,
}

impl<'tree> Marks<'tree> {
    fn new(statements: usize, window: Range<usize>) -> Self {
        Self {
            size: statements.div_ceil(BLOCKS),
            count: 0,
            previous: None,
            next: window.start,
            window,
            blocks: Vec::new(),
            root: Vec::new(),
            end: Vec::new(),
        }
    }

    /// Notes the next top-level statement, before the walk collects its rows.
    pub(super) fn enter(
        &mut self,
        statement: Node<'tree>,
        rules: &dyn GrammarRules,
        lengths: impl FnOnce() -> Vec<usize>,
    ) {
        if self
            .previous
            .is_none_or(|previous| self.count >= self.size && divides(rules, previous, statement))
        {
            self.blocks.push(Block {
                first: self.next,
                lengths: lengths(),
            });
            self.count = 0;
        }
        self.count += 1;
        self.next += 1;
        self.previous = Some(statement);
    }
}

/// Whether a block can end between two neighbouring statements.
fn divides(rules: &dyn GrammarRules, previous: Node<'_>, next: Node<'_>) -> bool {
    previous.end_position().row < next.start_position().row && rules.closes_block(previous)
}

/// The blocks an edit leaves out of the next walk.
struct Kept {
    /// Blocks before the edit.
    front: usize,
    /// First block after the edit.
    back: usize,
    /// New statements between them.
    window: Range<usize>,
    place: Place,
}

/// The rows of one walk, before the checks over the whole file.
struct Walked<'source, 'tree> {
    extraction: Extraction,
    /// The links of a walk over the whole file.
    visits: Option<Visits<'tree>>,
    capture: Capture<'source>,
    /// Elements and blocks to keep; `None` for a source with positions too large for them.
    kept: Option<(Vec<KeptElement>, Blocks)>,
}

/// Collects the rows of the tree `held` keeps for the source, from its last walk where the edit
/// since then left them unchanged. Without such a walk the whole file is walked.
///
/// `capture` starts an empty capture of the source. The links of the walk come back too when it
/// covered the whole file.
///
/// # Errors
///
/// Returns [`RiftError`] as [`super::extract_with_capture`] does.
pub(crate) fn extract_held<'source, 'tree>(
    walk: Walk<'_, 'tree>,
    capture: impl Fn() -> Capture<'source>,
    held: Option<&mut HeldTree>,
) -> Result<(Extraction, Capture<'source>, Option<Visits<'tree>>), RiftError> {
    let walks = held.and_then(HeldTree::walks);
    let Some((walks, context)) = walks.and_then(|walks| Some((walks, walk.rules.walk_context()?)))
    else {
        let mut capture = capture();
        let (extraction, visits) = walk.run(Some(&mut capture), None)?;
        return Ok((extraction, capture, Some(visits)));
    };
    let edited = walks.edited;
    let followed = edited.and_then(|edited| walk.follow(edited, &context, capture()));
    #[cfg(test)]
    {
        *walks.followed = followed.is_some();
    }
    let walked = match followed {
        Some(walked) => walked,
        None => walk.whole(capture())?,
    };
    if let Some(place) = walks.kept {
        *place = walked.kept.and_then(|(elements, blocks)| {
            let (_, symbols, export_bindings) = &walked.extraction;
            Some(KeptWalk {
                limits: walk.limits,
                context,
                root: Statement::of(walk.root)?,
                text_end: text_end(walk.source.text)?,
                blocks,
                elements,
                symbols: symbols.clone(),
                export_bindings: export_bindings.clone(),
                captured: walked.capture.rows(),
            })
        });
    }
    Ok((walked.extraction, walked.capture, walked.visits))
}

impl<'tree> Walk<'_, 'tree> {
    fn whole<'source>(
        self,
        mut capture: Capture<'source>,
    ) -> Result<Walked<'source, 'tree>, RiftError> {
        let statements = self.root.named_child_count();
        let mut marks = Marks::new(statements, 0..statements);
        let (extraction, visits) = self.run(Some(&mut capture), Some(&mut marks))?;
        let kept = kept_elements(&extraction.0, &visits).zip(self.statements());
        Ok(Walked {
            extraction,
            visits: Some(visits),
            capture,
            kept: kept.map(|(elements, statements)| {
                let blocks = Blocks {
                    statements,
                    blocks: marks.blocks,
                    root: marks.root,
                    end: marks.end,
                };
                (elements, blocks)
            }),
        })
    }

    /// Walks the statements `edited` changed and joins their rows with the kept ones. `None`
    /// when a kept row has no clear new place or the walk meets a bound.
    fn follow<'source>(
        self,
        edited: EditedWalk,
        context: &WalkContext,
        mut capture: Capture<'source>,
    ) -> Option<Walked<'source, 'tree>> {
        let EditedWalk { change, walk: old } = edited;
        if old.limits != self.limits {
            return None;
        }
        let statements = self.statements()?;
        let kept = self.kept_blocks(&old, change, &statements)?;
        if !context.agrees(&old.context, kept.place, self.source.text) {
            return None;
        }
        let mut marks = Marks::new(statements.len(), kept.window.clone());
        let (extraction, visits) = self.run(Some(&mut capture), Some(&mut marks)).ok()?;
        let walked = kept_elements(&extraction.0, &visits)?;
        let (_, mut symbols, mut export_bindings) = extraction;

        let (front, back) = (
            old.blocks.lengths(kept.front),
            old.blocks.lengths(kept.back),
        );
        let bounds = (0..marks.end.len())
            .map(|list| {
                Some(Bounds {
                    root: (*old.blocks.root.get(list)?, *marks.root.get(list)?),
                    front: *front.get(list)?,
                    back: *back.get(list)?,
                    edited: marks.end[list],
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let blocks = joined_blocks(&old.blocks, &kept, marks, statements, &bounds)?;
        let elements = joined_elements(walked, &old.elements, *bounds.first()?, kept.place)?;
        if elements.len() > self.limits.syntax_elements_max() {
            return None;
        }
        let mut join = Join::new(kept.place, bounds.into_iter());
        // The elements are the first list.
        join.bounds.next()?;
        join.rows(&mut symbols, old.symbols)?;
        join.rows(&mut export_bindings, old.export_bindings)?;
        capture.join(old.captured, &mut join)?;
        Some(Walked {
            extraction: (
                document_elements(&elements, self.language)?,
                symbols,
                export_bindings,
            ),
            visits: None,
            capture,
            kept: Some((elements, blocks)),
        })
    }

    /// The top-level statements of the tree.
    fn statements(self) -> Option<Vec<Statement>> {
        let mut cursor = self.root.walk();
        self.root
            .named_children(&mut cursor)
            .map(Statement::of)
            .collect()
    }

    /// The blocks of `old` that end before `change` or start after it; `None` without one.
    fn kept_blocks(
        self,
        old: &KeptWalk,
        mut change: Change,
        statements: &[Statement],
    ) -> Option<Kept> {
        let mut cursor = self.root.walk();
        let nodes = self
            .root
            .named_children(&mut cursor)
            .collect::<Vec<Node<'_>>>();
        // The kept rows are those of a text without an error.
        for broken in nodes.iter().filter(|node| node.has_error()) {
            change.cover(&broken.byte_range());
        }
        let divided = |statement: usize| {
            let previous = statement.checked_sub(1).and_then(|last| nodes.get(last));
            previous
                .zip(nodes.get(statement))
                .is_none_or(|(previous, next)| divides(self.rules, *previous, *next))
        };
        let blocks = &old.blocks;
        let change_start = u64::try_from(change.start).ok()?;
        let change_end = u64::try_from(change.old_end).ok()?;
        let last = |block: usize| {
            blocks
                .statements
                .get(blocks.first(block + 1).checked_sub(1)?)
        };
        let mut front = (0..blocks.blocks.len())
            .take_while(|&block| last(block).is_some_and(|last| last.range.end < change_start))
            .count();
        // A statement can grow over space that belonged to none.
        let ends_as_before = |statement: usize| {
            let last = statement.checked_sub(1);
            last.is_none_or(|last| statements.get(last) == blocks.statements.get(last))
        };
        while !(divided(blocks.first(front)) && ends_as_before(blocks.first(front))) {
            front -= 1;
        }
        let behind = |block: usize| {
            let first = blocks.statements.get(blocks.first(block));
            first.is_some_and(|first| first.range.start > change_end)
        };
        let mut back = blocks.blocks.len();
        while back > front && behind(back - 1) {
            back -= 1;
        }
        // Statements after the edit keep their distance from the end of the file.
        let place_of = |block: usize| {
            let after = blocks.statements.len().checked_sub(blocks.first(block))?;
            statements.len().checked_sub(after)
        };
        let new_end = text_end(self.source.text)?;
        let starts_as_before = |block: usize, statement: usize| {
            let old_statement = blocks.statements.get(blocks.first(block));
            old_statement
                .zip(statements.get(statement))
                .is_none_or(|(old_statement, new)| {
                    old_statement.kind == new.kind
                        && old_statement.range.start + new_end == new.range.start + old.text_end
                })
        };
        while !(divided(place_of(back)?) && starts_as_before(back, place_of(back)?)) {
            back += 1;
        }
        let window = blocks.first(front)..place_of(back)?;
        if window.start > window.end || (front == 0 && back == blocks.blocks.len()) {
            return None;
        }

        let (root, old_root) = (Statement::of(self.root)?, old.root);
        let before = blocks.statements.get(..window.start)?;
        let after = blocks.statements.get(blocks.first(back)..)?;
        let place = Place {
            front_end: before
                .last()
                .map_or(root.range.start, |last| last.range.end),
            back: after
                .first()
                .zip(statements.get(window.end))
                .map(|(old, new)| (old.range.start, new.range.start)),
            ends: [
                (old_root.range.end, root.range.end),
                (old.text_end, new_end),
            ],
        };
        let unmoved = old_root.kind == root.kind
            && old_root.range.start == root.range.start
            && place
                .ends
                .iter()
                .all(|&(old, new)| place.position(old) == Some(new))
            && *before == statements[..window.start]
            && after
                .iter()
                .zip(&statements[window.end..])
                .all(|(old, new)| {
                    old.kind == new.kind && old.range.moved(place) == Some(new.range)
                });
        unmoved.then_some(Kept {
            front,
            back,
            window,
            place,
        })
    }
}

fn text_end(text: &str) -> Option<u64> {
    u64::try_from(text.len()).ok()
}

/// The blocks of the joined walk: the kept ones at their new places around the walked ones.
fn joined_blocks(
    old: &Blocks,
    kept: &Kept,
    marks: Marks<'_>,
    statements: Vec<Statement>,
    bounds: &[Bounds],
) -> Option<Blocks> {
    let lengths = |lengths: &[usize], place: fn(Bounds, usize) -> Option<usize>| {
        lengths
            .iter()
            .zip(bounds)
            .map(|(&length, &bounds)| place(bounds, length))
            .collect::<Option<Vec<_>>>()
    };
    let mut blocks = Vec::with_capacity(old.blocks.len() + marks.blocks.len());
    for block in old.blocks.get(..kept.front)? {
        blocks.push(Block {
            first: block.first,
            lengths: lengths(&block.lengths, Bounds::before)?,
        });
    }
    for block in marks.blocks {
        blocks.push(Block {
            first: block.first,
            lengths: lengths(&block.lengths, Bounds::within)?,
        });
    }
    let after = old.first(kept.back);
    for block in old.blocks.get(kept.back..)? {
        blocks.push(Block {
            first: block.first - after + kept.window.end,
            lengths: lengths(&block.lengths, Bounds::after)?,
        });
    }
    Some(Blocks {
        statements,
        blocks,
        end: lengths(&old.end, Bounds::after)?,
        root: marks.root,
    })
}

/// The elements of a walk in their kept form.
fn kept_elements(elements: &[SyntaxElement], visits: &Visits<'_>) -> Option<Vec<KeptElement>> {
    elements
        .iter()
        .zip(&visits.syntax_elements)
        .map(|(element, node)| {
            Some(KeptElement {
                start: u32::try_from(element.range.start).ok()?,
                end: u32::try_from(element.range.end).ok()?,
                parent: u32::try_from(element.parent.unwrap_or(0)).ok()?,
                kind: node.kind_id(),
                has_error: element.has_error,
            })
        })
        .collect()
}

/// The kept elements around the walked ones, which start with the root.
fn joined_elements(
    walked: Vec<KeptElement>,
    old: &[KeptElement],
    bounds: Bounds,
    place: Place,
) -> Option<Vec<KeptElement>> {
    let position = |position: u32| u32::try_from(place.position(u64::from(position))?).ok();
    // A statement stays under the root, which is the first element of every walk.
    let under = |parent: u32, index: fn(Bounds, usize) -> Option<usize>| match parent {
        0 => Some(0),
        parent => u32::try_from(index(bounds, usize::try_from(parent).ok()?)?).ok(),
    };
    let moved = |element: &KeptElement, index: fn(Bounds, usize) -> Option<usize>| {
        Some(KeptElement {
            start: position(element.start)?,
            end: position(element.end)?,
            parent: under(element.parent, index)?,
            ..*element
        })
    };
    let mut elements = Vec::with_capacity(old.len() + walked.len());
    let mut walked = walked.into_iter();
    elements.extend(walked.by_ref().take(bounds.root.1));
    for element in old.get(bounds.root.0..bounds.front)? {
        elements.push(moved(element, Bounds::before)?);
    }
    for element in walked {
        elements.push(KeptElement {
            parent: under(element.parent, Bounds::within)?,
            ..element
        });
    }
    for element in old.get(bounds.back..)? {
        elements.push(moved(element, Bounds::after)?);
    }
    Some(elements)
}

/// The elements of a document from their kept form.
fn document_elements(elements: &[KeptElement], language: &Language) -> Option<Vec<SyntaxElement>> {
    let grammar = SyntaxNames::new(language)?.grammar();
    elements
        .iter()
        .enumerate()
        .map(|(index, element)| {
            Some(SyntaxElement {
                kind: grammar.node_kind_for_id(element.kind)?,
                range: ByteRange {
                    start: u64::from(element.start),
                    end: u64::from(element.end),
                },
                parent: match index {
                    0 => None,
                    _ => Some(usize::try_from(element.parent).ok()?),
                },
                has_error: element.has_error,
            })
        })
        .collect()
}
