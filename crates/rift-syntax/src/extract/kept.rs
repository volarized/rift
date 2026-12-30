//! The rows of one walk, kept so that the next edit of the source walks only what it changes.
//!
//! A walk is kept in blocks of top-level statements. An edit walks the blocks it touches again
//! and moves the rows of the others to their new places. The members of a large module, class or
//! impl are divided the same way, and an edit in its body walks the elements down to that body
//! and the blocks of members it touches. The rows are kept as the walk collected
//! them: every pass over the whole file runs again over all of them, as after a whole walk.
//!
//! The rows of a statement depend on the statement, on the end of the file, and on what
//! [`GrammarRules::walk_context`] names. Those of a member also depend on the text before the
//! body around it, which such an edit leaves unchanged. When any of that has no clear new place or value, the
//! whole file is walked.
//!
//! Rows are kept for texts without a syntax error only. The walk of a text with one follows them
//! too, and walks every statement that holds an error.

use std::ops::Range;

use get_size2::GetSize;
use rift_protocol::read::Language;
use tree_sitter::Node;

use super::moved::{Bounds, Part, SPINE_MAX};
use super::{
    Extraction, GrammarRules, Join, Moved, Place, RepeatedNames, Visits, Walk, byte_range,
};
use crate::document::{ByteRange, SyntaxElement, SyntaxExportBinding, SyntaxSymbol};
use crate::failure::RiftError;
use crate::provider::SyntaxLimits;
use crate::static_analysis::{Capture, CapturedRows};
use crate::{HeldTree, SyntaxNames};

/// Blocks a walk is divided into. A file with fewer statements has one for each.
const BLOCKS: usize = 256;

/// Blocks the members of one large statement are divided into.
const MEMBER_BLOCKS: usize = 64;

/// Bytes of a statement whose members are divided. Tests divide small ones too.
const DIVIDED_BYTES_MIN: usize = if cfg!(test) { 256 } else { 64 << 10 };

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

    /// The start of the file's scope in the rows of its statements, for a tree under `root`.
    fn scope_start(&self, root: Statement) -> u64 {
        match self {
            // The scope of a module begins with its text.
            Self::Python(_) => 0,
            Self::Rust(_) | Self::EcmaScript(_) => root.range.start,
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

/// What the members of one body depend on in the rest of it, by value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MemberContext {
    /// Names the body exports apart from their declarations.
    pub(crate) exported: Vec<String>,
    /// Whether the body states what it exports.
    pub(crate) closed: bool,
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
    bodies: Vec<Body>,
    elements: Vec<KeptElement>,
    symbols: Vec<SyntaxSymbol>,
    export_bindings: Vec<SyntaxExportBinding>,
    captured: CapturedRows,
    repeated_name_bytes: usize,
}

impl KeptWalk {
    /// Bytes this walk holds, without the blocks of the file, whose number is bounded.
    pub(crate) fn retained_bytes(&self) -> usize {
        std::mem::size_of_val(self.elements.as_slice())
            + self.symbols.iter().map(GetSize::get_size).sum::<usize>()
            + std::mem::size_of_val(self.export_bindings.as_slice())
            + self.captured.retained_bytes()
            + self.context.retained_bytes()
            + self.bodies.iter().map(Body::retained_bytes).sum::<usize>()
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

/// The kind and place of one statement or member, or of an element around them.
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

    fn moved(self, place: Place) -> Option<Self> {
        Some(Self {
            range: self.range.moved(place)?,
            ..self
        })
    }
}

/// The named children of one element.
#[derive(Debug)]
struct Siblings<'tree> {
    nodes: Vec<Node<'tree>>,
    statements: Vec<Statement>,
}

impl<'tree> Siblings<'tree> {
    fn of(parent: Node<'tree>) -> Option<Self> {
        let nodes = parent
            .named_children(&mut parent.walk())
            .collect::<Vec<_>>();
        let statements = nodes
            .iter()
            .map(|node| Statement::of(*node))
            .collect::<Option<Vec<_>>>()?;
        Some(Self { nodes, statements })
    }
}

/// A run of neighbouring statements, up to the next block.
#[derive(Debug, Clone)]
struct Block {
    /// Position of its first statement among its siblings.
    first: usize,
    /// Length of every row list before its first statement.
    lengths: Vec<usize>,
}

/// The statements of the file or the members of one body, and the rows each block of them
/// added.
#[derive(Debug, Clone)]
#[expect(
    clippy::struct_field_names,
    reason = "the blocks stand beside the statements they divide"
)]
struct Blocks {
    statements: Vec<Statement>,
    blocks: Vec<Block>,
    /// Length of every row list after the element around them and after the last of them.
    root: Vec<usize>,
    end: Vec<usize>,
}

/// A large top-level statement whose members are divided.
#[derive(Debug, Clone)]
struct Body {
    /// Position of the statement among the statements of the file.
    statement: usize,
    /// The elements from the statement down to its body, which holds the members and ends it.
    spine: Vec<Statement>,
    context: MemberContext,
    members: Blocks,
}

impl Body {
    fn retained_bytes(&self) -> usize {
        let lengths = self.members.end.len() * (self.members.blocks.len() + 2);
        let exported = self.context.exported.iter();
        exported.map(String::len).sum::<usize>()
            + std::mem::size_of_val(self.members.statements.as_slice())
            + lengths * std::mem::size_of::<usize>()
    }

    /// This body, all of whose rows an edit left unchanged in `part` of the joined walk.
    fn moved(self, statement: usize, place: Place, part: Part, bounds: &[Bounds]) -> Option<Self> {
        let moved = |statements: Vec<Statement>| {
            let statements = statements.into_iter();
            statements
                .map(|statement| statement.moved(place))
                .collect::<Option<Vec<_>>>()
        };
        let members = self.members.placed(part, bounds)?;
        Some(Self {
            statement,
            spine: moved(self.spine)?,
            members: Blocks {
                statements: moved(self.members.statements)?,
                ..members
            },
            ..self
        })
    }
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

    /// These blocks with the lengths of the joined walk, which holds them in `part`.
    fn placed(&self, part: Part, bounds: &[Bounds]) -> Option<Self> {
        let blocks = self.blocks.iter();
        Some(Self {
            statements: Vec::new(),
            blocks: blocks
                .map(|block| block.placed(block.first, part, bounds))
                .collect::<Option<_>>()?,
            root: placed(&self.root, part, bounds)?,
            end: placed(&self.end, part, bounds)?,
        })
    }
}

impl Block {
    fn placed(&self, first: usize, part: Part, bounds: &[Bounds]) -> Option<Self> {
        Some(Self {
            first,
            lengths: placed(&self.lengths, part, bounds)?,
        })
    }
}

/// The lengths `part` of a walk had at one place, in the joined walk.
fn placed(lengths: &[usize], part: Part, bounds: &[Bounds]) -> Option<Vec<usize>> {
    lengths
        .iter()
        .zip(bounds)
        .map(|(&length, bounds)| bounds.length(part, length))
        .collect()
}

/// Divides one list of siblings into blocks while the walk visits them.
#[derive(Debug)]
struct Division<'tree> {
    /// The siblings to walk.
    window: Range<usize>,
    /// Statements a block holds at least.
    size: usize,
    /// Statements in the last block.
    count: usize,
    previous: Option<Node<'tree>>,
    next: usize,
    blocks: Vec<Block>,
    root: Vec<usize>,
    end: Vec<usize>,
}

impl<'tree> Division<'tree> {
    fn new(statements: usize, blocks: usize) -> Self {
        Self {
            window: 0..statements,
            size: statements.div_ceil(blocks),
            count: 0,
            previous: None,
            next: 0,
            blocks: Vec::new(),
            root: Vec::new(),
            end: Vec::new(),
        }
    }

    fn within(self, window: Range<usize>) -> Self {
        Self {
            next: window.start,
            window,
            ..self
        }
    }

    fn enter(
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

    fn blocks(self, statements: Vec<Statement>) -> Blocks {
        Blocks {
            statements,
            blocks: self.blocks,
            root: self.root,
            end: self.end,
        }
    }
}

/// A large statement of the tree to walk, whose members are divided.
#[derive(Debug)]
struct LargeStatement<'tree> {
    /// Its position among the statements of the file.
    position: usize,
    /// The id of its body.
    body: usize,
    spine: Vec<Statement>,
    context: MemberContext,
    members: Siblings<'tree>,
    division: Division<'tree>,
}

/// Divides one walk into blocks while it runs.
#[derive(Debug)]
pub(super) struct Marks<'tree> {
    statements: Division<'tree>,
    /// The large ones among the statements to walk, in the order of the source.
    large: Vec<LargeStatement<'tree>>,
    /// How many of them the walk has entered the body of.
    entered: usize,
    /// The visit index of the last entered body while the walk is inside it.
    body: Option<usize>,
}

impl<'tree> Marks<'tree> {
    fn new(statements: Division<'tree>, large: Vec<LargeStatement<'tree>>) -> Self {
        Self {
            statements,
            large,
            entered: 0,
            body: None,
        }
    }

    /// Notes the next element, before the walk collects its rows. `parent` is the visit index
    /// of the element around it.
    pub(super) fn enter(
        &mut self,
        element: Node<'tree>,
        parent: Option<usize>,
        rules: &dyn GrammarRules,
        lengths: impl Fn() -> Vec<usize>,
    ) {
        if parent == Some(0) {
            self.leave(&lengths);
            self.statements.enter(element, rules, lengths);
        } else if parent.is_some()
            && parent == self.body
            && let Some(large) = self.entered.checked_sub(1)
        {
            self.large[large].division.enter(element, rules, lengths);
        }
    }

    /// Select children before descent so unvisited siblings never enter a queue.
    pub(super) fn window(
        &mut self,
        element: Node<'tree>,
        index: usize,
        lengths: impl Fn() -> Vec<usize>,
    ) -> Range<usize> {
        let division = if index == 0 {
            &mut self.statements
        } else if let Some(large) = self.large.get_mut(self.entered)
            && large.body == element.id()
        {
            self.entered += 1;
            self.body = Some(index);
            &mut large.division
        } else {
            return 0..element.named_child_count();
        };
        division.root = lengths();
        division.window.clone()
    }

    /// Notes the end of the walk.
    pub(super) fn finish(&mut self, lengths: impl Fn() -> Vec<usize>) {
        self.leave(&lengths);
        self.statements.end = lengths();
    }

    fn leave(&mut self, lengths: &impl Fn() -> Vec<usize>) {
        if self.body.take().is_some()
            && let Some(large) = self.entered.checked_sub(1)
        {
            self.large[large].division.end = lengths();
        }
    }
}

/// Whether a block can end between two neighbouring statements.
fn divides(rules: &dyn GrammarRules, previous: Node<'_>, next: Node<'_>) -> bool {
    previous.end_position().row < next.start_position().row && rules.closes_block(previous)
}

/// The blocks of one list of siblings that an edit leaves out of the next walk.
struct Window {
    /// Blocks before the edit.
    front: usize,
    /// First block after the edit.
    back: usize,
    /// New siblings between them.
    walked: Range<usize>,
}

impl Window {
    /// Whether the walk covers every block of `old`.
    fn covers(&self, old: &Blocks) -> bool {
        self.front == 0 && self.back == old.blocks.len()
    }

    /// The end of the last sibling before the edit, and the starts of the first one after it in
    /// the old and in the new text.
    fn borders(&self, old: &Blocks, new: &[Statement]) -> (Option<u64>, Option<(u64, u64)>) {
        let last = self.walked.start.checked_sub(1);
        let last = last.and_then(|last| old.statements.get(last));
        let first = old.statements.get(old.first(self.back));
        (
            last.map(|last| last.range.end),
            first
                .zip(new.get(self.walked.end))
                .map(|(old, new)| (old.range.start, new.range.start)),
        )
    }

    /// Whether the siblings around the edit are the same in `old` and `new` but for `place`.
    fn keeps(&self, old: &Blocks, new: &[Statement], place: Place) -> bool {
        let after = old.statements.get(old.first(self.back)..);
        old.statements.get(..self.walked.start) == new.get(..self.walked.start)
            && after
                .zip(new.get(self.walked.end..))
                .is_some_and(|(old, new)| {
                    let old = old.iter().map(|statement| statement.moved(place));
                    old.eq(new.iter().map(|statement| Some(*statement)))
                })
    }
}

/// The large statement around an edit.
struct KeptBody {
    /// Its position among the bodies of the kept walk and among the large statements to walk.
    old: usize,
    new: usize,
    /// Its position among the statements of the file.
    statement: usize,
    members: Window,
}

/// What an edit leaves out of the next walk.
struct Kept<'tree> {
    statements: Window,
    body: Option<KeptBody>,
    /// The large ones among the statements to walk.
    large: Vec<LargeStatement<'tree>>,
    place: Place,
}

/// The rows of one walk, before the checks over the whole file.
struct Walked<'source> {
    extraction: Extraction,
    capture: Capture<'source>,
    /// Elements, blocks and divided bodies to keep; `None` for a source with positions too
    /// large for them.
    kept: Option<(Vec<KeptElement>, Blocks, Vec<Body>)>,
    /// Bytes of container names repeated by the rows. A walk that follows an earlier one adds
    /// to the count of that one, so names an edit removed count until the next whole walk.
    repeated_name_bytes: usize,
}

/// Collects the rows of the tree `held` keeps for the source, from its last walk where the edit
/// since then left them unchanged. Without such a walk the whole file is walked.
///
/// `capture` starts an empty capture of the source.
///
/// # Errors
///
/// Returns [`RiftError`] as [`super::extract_with_capture`] does.
pub(crate) fn extract_held<'source, 'tree>(
    walk: Walk<'_, 'tree>,
    capture: impl Fn() -> Capture<'source>,
    held: Option<&mut HeldTree>,
) -> Result<(Extraction, Capture<'source>), RiftError> {
    let walks = held.and_then(HeldTree::walks);
    let Some((walks, context)) = walks.and_then(|walks| Some((walks, walk.rules.walk_context()?)))
    else {
        let mut capture = capture();
        let (extraction, _) = walk.run(Some(&mut capture), None, false)?;
        return Ok((extraction, capture));
    };
    let edited = walks.edited;
    let followed = edited.and_then(|edited| walk.follow(edited, &context, capture()));
    #[cfg(test)]
    {
        *walks.followed = followed.is_some();
    }
    crate::work::check(0)?;
    let walked = match followed {
        Some(walked) => walked,
        None => walk.whole(capture())?,
    };
    if let Some(place) = walks.kept {
        *place = walked.kept.and_then(|(elements, blocks, bodies)| {
            let (_, symbols, export_bindings) = &walked.extraction;
            Some(KeptWalk {
                limits: walk.limits,
                context,
                root: Statement::of(walk.root)?,
                text_end: text_end(walk.source.text)?,
                blocks,
                bodies,
                elements,
                symbols: symbols.clone(),
                export_bindings: export_bindings.clone(),
                captured: walked.capture.rows(),
                repeated_name_bytes: walked.repeated_name_bytes,
            })
        });
    }
    Ok((walked.extraction, walked.capture))
}

impl<'tree> Walk<'_, 'tree> {
    fn whole(self, mut capture: Capture<'_>) -> Result<Walked<'_>, RiftError> {
        let Some(statements) = Siblings::of(self.root) else {
            let (extraction, visits) = self.run(Some(&mut capture), None, false)?;
            return Ok(Walked {
                extraction,
                repeated_name_bytes: visits.repeated_name_bytes,
                capture,
                kept: None,
            });
        };
        let count = statements.nodes.len();
        let large = self.large_statements(&statements.nodes, 0..count);
        let mut marks = Marks::new(Division::new(count, BLOCKS), large);
        let (extraction, visits) = self.run(Some(&mut capture), Some(&mut marks), false)?;
        let kept = kept_elements(&extraction.0, &visits).map(|elements| {
            let bodies = marks.large.into_iter().map(|large| Body {
                statement: large.position,
                spine: large.spine,
                context: large.context,
                members: large.division.blocks(large.members.statements),
            });
            let blocks = marks.statements.blocks(statements.statements);
            (elements, blocks, bodies.collect())
        });
        Ok(Walked {
            extraction,
            repeated_name_bytes: visits.repeated_name_bytes,
            capture,
            kept,
        })
    }

    /// Walks the statements `edited` changed and joins their rows with the kept ones. `None`
    /// when a kept row has no clear new place or the walk meets a bound.
    fn follow<'source>(
        self,
        edited: EditedWalk,
        context: &WalkContext,
        mut capture: Capture<'source>,
    ) -> Option<Walked<'source>> {
        let EditedWalk { change, walk: old } = edited;
        if old.limits != self.limits {
            return None;
        }
        let statements = Siblings::of(self.root)?;
        let mut kept = self.kept_parts(&old, change, &statements)?;
        if !context.agrees(&old.context, kept.place, self.source.text) {
            return None;
        }
        let division = Division::new(statements.nodes.len(), BLOCKS);
        let mut marks = Marks::new(
            division.within(kept.statements.walked.clone()),
            std::mem::take(&mut kept.large),
        );
        let (extraction, visits) = self.run(Some(&mut capture), Some(&mut marks), false).ok()?;
        // Past the bound the whole walk decides: it counts only the names that are left.
        let mut repeated = RepeatedNames::within(self.limits);
        repeated.count(old.repeated_name_bytes, 1).ok()?;
        repeated.count(visits.repeated_name_bytes, 1).ok()?;
        let walked = kept_elements(&extraction.0, &visits)?;
        let (_, mut symbols, mut export_bindings) = extraction;

        let bounds = joined_bounds(&old, &kept, &marks)?;
        let elements = joined_elements(walked, &old.elements, *bounds.first()?, kept.place)?;
        if !self.limits.accepts_rows(elements.len()) {
            return None;
        }
        let bodies = joined_bodies(&old.blocks, old.bodies, &kept, marks.large, &bounds)?;
        let around = kept.body.as_ref().map(|body| body.statement);
        let blocks = joined_blocks(
            &old.blocks,
            &kept.statements,
            marks.statements,
            statements.statements,
            [Part::Walked(0), Part::Kept(0), Part::Kept(3)],
            |first| walked_part(first, around),
            &bounds,
        )?;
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
            capture,
            kept: Some((elements, blocks, bodies)),
            repeated_name_bytes: repeated.bytes,
        })
    }

    /// The large ones of the statements in `window` whose members can be walked apart.
    fn large_statements(
        self,
        statements: &[Node<'tree>],
        window: Range<usize>,
    ) -> Vec<LargeStatement<'tree>> {
        let statements = statements.iter().enumerate().take(window.end);
        statements
            .skip(window.start)
            .filter(|(_, node)| node.end_byte() - node.start_byte() >= DIVIDED_BYTES_MIN)
            .filter_map(|(position, node)| self.large_statement(position, *node))
            .collect()
    }

    /// `None` when no body whose members can be walked apart ends the statement.
    fn large_statement(
        self,
        position: usize,
        statement: Node<'tree>,
    ) -> Option<LargeStatement<'tree>> {
        let mut spine = vec![Statement::of(statement)?];
        let mut owner = statement;
        while spine.len() < SPINE_MAX {
            let last = owner.named_child_count().checked_sub(1)?;
            let body = owner.named_child(u32::try_from(last).ok()?)?;
            spine.push(Statement::of(body)?);
            if let Some(context) = self.rules.member_context(owner, body, self.source.text) {
                let members = Siblings::of(body)?;
                return Some(LargeStatement {
                    position,
                    body: body.id(),
                    spine,
                    context,
                    division: Division::new(members.nodes.len(), MEMBER_BLOCKS),
                    members,
                });
            }
            owner = body;
        }
        None
    }

    /// The parts of `old` that end before `change` or start after it; `None` without one.
    fn kept_parts(
        self,
        old: &KeptWalk,
        mut change: Change,
        statements: &Siblings<'tree>,
    ) -> Option<Kept<'tree>> {
        // The kept rows are those of a text without an error.
        for broken in statements.nodes.iter().filter(|node| node.has_error()) {
            change.cover(&broken.byte_range());
        }
        let text_ends = (old.text_end, text_end(self.source.text)?);
        let window = self.window(&old.blocks, statements, change, text_ends)?;
        let mut large = self.large_statements(&statements.nodes, window.walked.clone());
        let body = self.kept_body(old, &mut large, change, text_ends);
        if body.is_none() && window.covers(&old.blocks) {
            return None;
        }

        let (root, old_root) = (Statement::of(self.root)?, old.root);
        let (last, first) = window.borders(&old.blocks, &statements.statements);
        let start = [old_root, root].map(|root| old.context.scope_start(root));
        let mut place = Place {
            start: start.into(),
            front_end: last.unwrap_or(0),
            back: first,
            ends: [text_ends; 2 + SPINE_MAX],
        };
        place.ends[0] = (old_root.range.end, root.range.end);
        if let Some(body) = &body {
            let (kept, new) = (&old.bodies[body.old], &large[body.new]);
            let (last, first) = body.members.borders(&kept.members, &new.members.statements);
            place.front_end = last.or(kept.spine.last().map(|body| body.range.start))?;
            place.back = first.or(place.back);
            let spine = kept.spine.iter().zip(&new.spine);
            for (ends, (old, new)) in place.ends[2..].iter_mut().zip(spine) {
                *ends = (old.range.end, new.range.end);
            }
        }
        let keeps = old_root.kind == root.kind
            && (old_root.range.start == root.range.start || place.front_end == 0)
            && place
                .ends
                .iter()
                .all(|&(old, new)| place.position(old) == Some(new))
            && window.keeps(&old.blocks, &statements.statements, place)
            && body.as_ref().is_none_or(|body| {
                let new = &large[body.new].members.statements;
                let members = &old.bodies[body.old].members;
                body.members.keeps(members, new, place)
            });
        keeps.then_some(Kept {
            statements: window,
            body,
            large,
            place,
        })
    }

    /// The large statement `change` lies in, when its text before the body is unchanged and
    /// blocks of its members are kept. It walks only the others then.
    fn kept_body(
        self,
        old: &KeptWalk,
        large: &mut [LargeStatement<'tree>],
        mut change: Change,
        text_ends: (u64, u64),
    ) -> Option<KeptBody> {
        let mut change_start = u64::try_from(change.start).ok()?;
        // The last one that starts before the change.
        let body = old.bodies.iter().rposition(|body| {
            let first = body.spine.first();
            first.is_some_and(|statement| statement.range.start < change_start)
        })?;
        let kept = &old.bodies[body];
        let new = large
            .iter()
            .position(|large| large.position == kept.statement)?;
        let statement = &mut large[new];
        let same = kept.context == statement.context
            && kept.spine.len() == statement.spine.len()
            && kept
                .spine
                .iter()
                .zip(&statement.spine)
                .all(|(old, new)| old.kind == new.kind && old.range.start == new.range.start);
        // Where no token closes the body, its last member ends with it: whether anything follows
        // that member changes with the edit behind it.
        for (spine, members) in [
            (&kept.spine, &kept.members.statements),
            (&statement.spine, &statement.members.statements),
        ] {
            let end = members.last()?.range.end;
            if end == spine.last()?.range.end {
                change_start = change_start.min(end);
            }
        }
        change.start = usize::try_from(change_start).ok()?;
        if !same || kept.spine.last()?.range.start >= change_start {
            return None;
        }
        let members = self.window(&kept.members, &statement.members, change, text_ends)?;
        if members.covers(&kept.members) {
            return None;
        }
        let division = Division::new(statement.members.nodes.len(), MEMBER_BLOCKS);
        statement.division = division.within(members.walked.clone());
        Some(KeptBody {
            old: body,
            new,
            statement: kept.statement,
            members,
        })
    }

    /// The blocks of `old` that end before `change` or start after it, for the `new` siblings.
    fn window(
        self,
        old: &Blocks,
        new: &Siblings<'_>,
        change: Change,
        (old_end, new_end): (u64, u64),
    ) -> Option<Window> {
        let (nodes, statements) = (&new.nodes, &new.statements);
        let divided = |statement: usize| {
            let previous = statement.checked_sub(1).and_then(|last| nodes.get(last));
            previous
                .zip(nodes.get(statement))
                .is_none_or(|(previous, next)| divides(self.rules, *previous, *next))
        };
        let change_start = u64::try_from(change.start).ok()?;
        let change_end = u64::try_from(change.old_end).ok()?;
        let last = |block: usize| old.statements.get(old.first(block + 1).checked_sub(1)?);
        let mut front = (0..old.blocks.len())
            .take_while(|&block| last(block).is_some_and(|last| last.range.end < change_start))
            .count();
        // A statement can grow over space that belonged to none.
        let ends_as_before = |statement: usize| {
            let last = statement.checked_sub(1);
            last.is_none_or(|last| statements.get(last) == old.statements.get(last))
        };
        while !(divided(old.first(front)) && ends_as_before(old.first(front))) {
            front -= 1;
        }
        let behind = |block: usize| {
            let first = old.statements.get(old.first(block));
            first.is_some_and(|first| first.range.start > change_end)
        };
        let mut back = old.blocks.len();
        while back > front && behind(back - 1) {
            back -= 1;
        }
        // Statements after the edit keep their distance from the last one and from the end of
        // the text.
        let place_of = |block: usize| {
            let after = old.statements.len().checked_sub(old.first(block))?;
            statements.len().checked_sub(after)
        };
        let starts_as_before = |block: usize, statement: usize| {
            let old_statement = old.statements.get(old.first(block));
            old_statement
                .zip(statements.get(statement))
                .is_none_or(|(old_statement, new)| {
                    old_statement.kind == new.kind
                        && old_statement.range.start + new_end == new.range.start + old_end
                })
        };
        while !(divided(place_of(back)?) && starts_as_before(back, place_of(back)?)) {
            back += 1;
        }
        let walked = old.first(front)..place_of(back)?;
        (walked.start <= walked.end).then_some(Window {
            front,
            back,
            walked,
        })
    }
}

fn text_end(text: &str) -> Option<u64> {
    u64::try_from(text.len()).ok()
}

/// The parts of every row list, in the order the lists are joined.
fn joined_bounds(old: &KeptWalk, kept: &Kept<'_>, marks: &Marks<'_>) -> Option<Vec<Bounds>> {
    let walked = &marks.statements;
    let front = old.blocks.lengths(kept.statements.front);
    let back = old.blocks.lengths(kept.statements.back);
    let body = kept.body.as_ref().map(|body| {
        let members = &old.bodies[body.old].members;
        (members, &marks.large[body.new].division, &body.members)
    });
    (0..walked.end.len())
        .map(|list| {
            let at = |lengths: &[usize]| lengths.get(list).copied();
            let (end, back) = (at(&walked.end)?, at(back)?);
            let mut walked_ends = [at(&walked.root)?, end, end, end];
            let mut kept = [
                (at(&old.blocks.root)?, at(front)?),
                (back, back),
                (back, back),
                (back, at(&old.blocks.end)?),
            ];
            if let Some((members, walked, window)) = &body {
                walked_ends[1] = at(&walked.root)?;
                walked_ends[2] = at(&walked.end)?;
                kept[1] = (at(&members.root)?, at(members.lengths(window.front))?);
                kept[2] = (at(members.lengths(window.back))?, at(&members.end)?);
            }
            Bounds::new(walked_ends, kept)
        })
        .collect()
}

/// The part that holds the walked statement at `position` of the file, when the edit lies in the
/// large statement at `around`. That one starts in the part before its members.
fn walked_part(position: usize, around: Option<usize>) -> Part {
    if around.is_some_and(|around| position > around) {
        Part::Walked(3)
    } else {
        Part::Walked(1)
    }
}

/// The blocks of one list of siblings in the joined walk: the kept ones at their new places
/// around the walked ones. `parts` hold the element around the siblings and the kept blocks
/// before and after the edit, `walked` the block that starts at a sibling.
fn joined_blocks(
    old: &Blocks,
    window: &Window,
    division: Division<'_>,
    statements: Vec<Statement>,
    parts: [Part; 3],
    walked: impl Fn(usize) -> Part,
    bounds: &[Bounds],
) -> Option<Blocks> {
    let [root, front, back] = parts;
    let mut blocks = Vec::with_capacity(old.blocks.len() + division.blocks.len());
    for block in old.blocks.get(..window.front)? {
        blocks.push(block.placed(block.first, front, bounds)?);
    }
    for block in division.blocks {
        blocks.push(block.placed(block.first, walked(block.first), bounds)?);
    }
    let after = old.first(window.back);
    for block in old.blocks.get(window.back..)? {
        let first = block.first - after + window.walked.end;
        blocks.push(block.placed(first, back, bounds)?);
    }
    Some(Blocks {
        statements,
        blocks,
        root: placed(&division.root, root, bounds)?,
        end: placed(&old.end, back, bounds)?,
    })
}

/// The divided bodies of the joined walk.
fn joined_bodies(
    statements: &Blocks,
    old: Vec<Body>,
    kept: &Kept<'_>,
    walked: Vec<LargeStatement<'_>>,
    bounds: &[Bounds],
) -> Option<Vec<Body>> {
    let window = &kept.statements;
    let after = statements.first(window.back);
    let mut bodies = Vec::with_capacity(old.len() + walked.len());
    for body in old
        .iter()
        .filter(|body| body.statement < window.walked.start)
    {
        let moved = body
            .clone()
            .moved(body.statement, kept.place, Part::Kept(0), bounds)?;
        bodies.push(moved);
    }
    for (position, large) in walked.into_iter().enumerate() {
        let around = kept.body.as_ref();
        let statements = large.members.statements;
        let members = if let Some(body) = around.filter(|body| body.new == position) {
            joined_blocks(
                &old.get(body.old)?.members,
                &body.members,
                large.division,
                statements,
                [Part::Walked(1), Part::Kept(1), Part::Kept(2)],
                |_| Part::Walked(2),
                bounds,
            )?
        } else {
            let part = walked_part(large.position, around.map(|body| body.statement));
            let blocks = large.division.blocks(Vec::new());
            Blocks {
                statements,
                ..blocks.placed(part, bounds)?
            }
        };
        bodies.push(Body {
            statement: large.position,
            spine: large.spine,
            context: large.context,
            members,
        });
    }
    for body in old.into_iter().filter(|body| body.statement >= after) {
        let statement = body.statement - after + window.walked.end;
        bodies.push(body.moved(statement, kept.place, Part::Kept(3), bounds)?);
    }
    Some(bodies)
}

/// The elements of a walk in their kept form.
fn kept_elements(elements: &[SyntaxElement], visits: &Visits<'_>) -> Option<Vec<KeptElement>> {
    elements
        .iter()
        .zip(&visits.kinds)
        .enumerate()
        .map(|(index, (element, &kind))| {
            crate::work::check(index).ok()?;
            Some(KeptElement {
                start: u32::try_from(element.range.start).ok()?,
                end: u32::try_from(element.range.end).ok()?,
                parent: u32::try_from(element.parent.unwrap_or(0)).ok()?,
                kind,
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
    let mut elements = Vec::with_capacity(old.len() + walked.len());
    let mut walked = walked.into_iter();
    for part in Part::all() {
        let rows = bounds.rows(part);
        if let Part::Walked(_) = part {
            for element in walked.by_ref().take(rows.len()) {
                crate::work::joining(elements.len())?;
                elements.push(KeptElement {
                    parent: under(element.parent, Bounds::walked_row)?,
                    ..element
                });
            }
            continue;
        }
        let first = elements.len();
        let kept = old.get(rows.clone())?;
        // A run of whole statements has no parents outside the run except
        // the file root. With both offsets unchanged the rows are identical.
        if first == rows.start
            && place.start.0 == place.start.1
            && (matches!(part, Part::Kept(0))
                || (matches!(part, Part::Kept(3))
                    && place.back.is_some_and(|(old, new)| old == new)))
        {
            for batch in kept.chunks(1024) {
                crate::work::joining(0)?;
                elements.extend_from_slice(batch);
            }
            continue;
        }
        for element in kept {
            crate::work::joining(elements.len())?;
            let parent = usize::try_from(element.parent).ok()?;
            let parent = if rows.contains(&parent) {
                u32::try_from(first + (parent - rows.start)).ok()?
            } else {
                under(element.parent, Bounds::kept_element)?
            };
            elements.push(KeptElement {
                start: position(element.start)?,
                end: position(element.end)?,
                parent,
                ..*element
            });
        }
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
            crate::work::joining(index)?;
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
