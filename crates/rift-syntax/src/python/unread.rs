//! Text of a damaged Python file that its tree does not hold as the source has it.
//!
//! The parser keeps going after an error. It can drop the header line of a definition, put
//! the statements below it into the suite before, or read declarations as the text of an
//! unclosed string. The columns of the lines tell where that happened.

mod lines;

use std::ops::Range;

use tree_sitter::Node;

pub(crate) use lines::{Held, Written, dedent, element_indentation, lines, written_names};
use lines::{element_column, has_text, last_line_end, least_column};

use super::{PythonKinds, PythonNodeKind, python_kinds};

/// A part of the source and the scope it stands in, by its place in [`UnreadText::scopes`].
#[derive(Debug)]
pub(crate) struct Place {
    pub(crate) range: Range<usize>,
    pub(crate) scope: usize,
}

/// The module, or a definition, lambda or comprehension.
#[derive(Debug)]
pub(crate) struct Scope<'tree> {
    pub(crate) element: Node<'tree>,
    /// The scope around it; the module names itself.
    outer: usize,
}

/// What the tree of a damaged file does not tell.
#[derive(Debug, Default)]
pub(crate) struct UnreadText<'tree> {
    /// Text without a readable statement, in source order. None begins inside another.
    pub(crate) places: Vec<Place>,
    /// The text of the places, cut where an element around it ends.
    pub(crate) ranges: Vec<Range<usize>>,
    /// Strings over several lines. An unclosed quote can hold declarations.
    pub(crate) strings: Vec<Place>,
    /// Each scope around a place or a string once, the module first.
    pub(crate) scopes: Vec<Scope<'tree>>,
}

impl<'tree> UnreadText<'tree> {
    /// The module, the first of the scopes.
    pub(crate) const MODULE: usize = 0;

    /// `scope` and the scopes around it, innermost first, without the module.
    pub(crate) fn around(&self, scope: usize) -> impl Iterator<Item = (usize, Node<'tree>)> {
        let mut next = scope;
        std::iter::from_fn(move || {
            let at = next;
            let scope = self.scopes.get(at).filter(|_| at != Self::MODULE)?;
            next = scope.outer;
            Some((at, scope.element))
        })
    }

    fn scope(&mut self, element: Node<'tree>, outer: usize) -> usize {
        self.scopes.push(Scope { element, outer });
        self.scopes.len() - 1
    }

    /// Whether an element that starts at `start` lies in unread text.
    pub(crate) fn holds(&self, start: usize) -> bool {
        let after = self
            .places
            .partition_point(|place| place.range.start <= start);
        self.places[..after]
            .last()
            .is_some_and(|place| start < place.range.end)
    }
}

/// The unread text below `root`; none without an error.
pub(crate) fn unread_text<'tree>(root: Node<'tree>, source: &str) -> UnreadText<'tree> {
    let mut walk = Walk {
        source,
        kinds: python_kinds(),
        around: Vec::new(),
        pending: Vec::new(),
        read: 0,
        found: UnreadText::default(),
    };
    if root.has_error() {
        walk.found.scope(root, UnreadText::MODULE);
        walk.statements(root, Some(0));
        while let Some((step, depth)) = walk.pending.pop() {
            walk.around.truncate(depth);
            match step {
                Step::Element(element) => walk.element(element),
                Step::Gap { range, before } => walk.place(&range, None, before),
            }
        }
    }
    walk.found
}

/// An element around the text at hand, and its column when it begins a line.
struct Around<'tree> {
    element: Node<'tree>,
    column: Option<usize>,
    /// The innermost scope that is or holds the element.
    scope: usize,
}

enum Step<'tree> {
    Element(Node<'tree>),
    /// Text between the statements of a suite, and the statement before it.
    Gap {
        range: Range<usize>,
        before: Option<Node<'tree>>,
    },
}

struct Walk<'source, 'tree> {
    source: &'source str,
    kinds: &'static PythonKinds,
    /// Outermost first, without the root.
    around: Vec<Around<'tree>>,
    /// With the number of elements around each step.
    pending: Vec<(Step<'tree>, usize)>,
    /// Where the last unread place ends.
    read: usize,
    found: UnreadText<'tree>,
}

impl<'tree> Walk<'_, 'tree> {
    fn element(&mut self, element: Node<'tree>) {
        if element.start_byte() < self.read {
            return;
        }
        if element.is_error() || element.is_missing() {
            let parent = self.around.last().map(|around| around.element);
            self.place(&element.byte_range(), parent, None);
            return;
        }
        let several_lines = element.start_position().row != element.end_position().row;
        if !element.has_error() && !several_lines {
            return;
        }
        if element.kind_id() == self.kinds.string {
            let range = element.byte_range();
            let last = self.found.strings.last();
            if several_lines && last.is_none_or(|last| last.range.end <= range.start) {
                let scope = self.scope();
                self.found.strings.push(Place { range, scope });
            }
            if !element.has_error() {
                return;
            }
        }
        let mut scope = self.scope();
        if self.is_scope(element.kind_id()) {
            scope = self.found.scope(element, scope);
        }
        self.around.push(Around {
            element,
            column: element_column(self.source, element),
            scope,
        });
        if element.kind_id() == self.kinds.block {
            self.statements(element, None);
            return;
        }
        let first = self.pending.len();
        let depth = self.around.len();
        let mut cursor = element.walk();
        let children = element.children(&mut cursor);
        self.pending
            .extend(children.map(|child| (Step::Element(child), depth)));
        self.pending[first..].reverse();
    }

    /// The statements of `suite` that stand at its `column`, and the text between them. Without
    /// a column, the first statement that begins a line tells it.
    fn statements(&mut self, suite: Node<'tree>, mut column: Option<usize>) {
        let first = self.pending.len();
        let depth = self.around.len();
        let mut gap = Gap::default();
        let mut before = None;
        let mut end = suite.start_byte();
        let mut cursor = suite.walk();
        for child in suite.children(&mut cursor) {
            end = child.end_byte();
            // A `;` between two statements, or a comment, is no unread text.
            let separator = !child.is_named() && !child.is_missing() && !suite.is_error();
            if separator || child.kind_id() == self.kinds.comment {
                continue;
            }
            let mut kept = !child.is_error()
                && !child.is_missing()
                && (!suite.is_error() || is_statement(child));
            if kept && suite.has_error() {
                if gap.holds(child.start_byte()) {
                    kept = false;
                } else if let Some(at) = element_column(self.source, child) {
                    kept = *column.get_or_insert(at) == at;
                }
            }
            if !kept {
                gap.add(self.source, &child.byte_range());
                continue;
            }
            if let Some(range) = gap.take() {
                self.pending.push((Step::Gap { range, before }, depth));
            }
            self.pending.push((Step::Element(child), depth));
            before = Some(child);
        }
        // The text of an unclosed string can stand behind the last element of the root.
        let rest = end..self.source.len();
        if suite.is_error() && has_text(self.source, &rest) {
            gap.add(self.source, &rest);
        }
        if let Some(range) = gap.take() {
            self.pending.push((Step::Gap { range, before }, depth));
        }
        self.pending[first..].reverse();
    }

    /// Adds the unread text at `range`, up to the end of each element that it leaves.
    fn place(
        &mut self,
        range: &Range<usize>,
        parent: Option<Node<'tree>>,
        before: Option<Node<'tree>>,
    ) {
        if range.start < self.read {
            return;
        }
        let mut end = range.end;
        // The rest of the element belongs to the definition that the text begins.
        if let Some(parent) = parent.filter(|parent| parent.kind_id() != self.kinds.block)
            && lines(self.source, range.clone())
                .any(|line| line.column.is_some() && line.header().is_some())
        {
            end = end.max(parent.end_byte());
        }
        let mut least = least_column(self.source, range.start..end);
        for around in self.around.iter().rev() {
            let outer = around.element.end_byte();
            let left = around
                .column
                .zip(least)
                .is_some_and(|(column, least)| least <= column);
            if left && outer > end {
                let more = least_column(self.source, end..outer);
                least = [least, more].into_iter().flatten().min();
                end = outer;
            }
        }
        let mut start = range.start;
        for around in self.around.iter().rev() {
            let cut = around.element.end_byte();
            if cut >= end {
                break;
            }
            if cut > start {
                self.found.ranges.push(start..cut);
                start = cut;
            }
        }
        self.found.ranges.push(start..end);
        let scope = self.continued(range.clone(), before);
        self.read = end;
        self.found.places.push(Place {
            range: range.start..end,
            scope,
        });
    }

    fn is_scope(&self, id: u16) -> bool {
        let kinds = self.kinds;
        [kinds.function, kinds.class, kinds.lambda].contains(&id)
            || kinds.comprehensions.contains(&id)
    }

    /// The innermost scope around the text at hand.
    fn scope(&self) -> usize {
        self.around
            .last()
            .map_or(UnreadText::MODULE, |around| around.scope)
    }

    /// The innermost scope of `range`: a definition that ends before it, when the first line
    /// of `range` continues its suite, else the one around the text at hand.
    fn continued(&mut self, range: Range<usize>, before: Option<Node<'tree>>) -> usize {
        let mut scope = self.scope();
        let Some(column) = lines(self.source, range).find_map(|line| line.column) else {
            return scope;
        };
        let mut last = before;
        while let Some(element) = last {
            if [self.kinds.function, self.kinds.class].contains(&element.kind_id())
                && element_indentation(self.source, element) < column
            {
                scope = self.found.scope(element, scope);
            }
            let mut cursor = element.walk();
            last = element
                .named_children(&mut cursor)
                .filter(|child| child.kind_id() != self.kinds.comment)
                .last();
        }
        scope
    }
}

fn is_statement(element: Node<'_>) -> bool {
    PythonNodeKind::from_kind(element.kind())
        .is_some_and(|kind| kind.is_statement() || kind.is_definition())
}

/// Neighboring elements of a suite that are no readable statements.
#[derive(Default)]
struct Gap {
    range: Option<Range<usize>>,
    /// The end of the line the text stops in. What follows there belongs to it.
    line_end: usize,
}

impl Gap {
    fn add(&mut self, source: &str, more: &Range<usize>) {
        let start = self.range.as_ref().map_or(more.start, |range| range.start);
        let range = start..more.end;
        if range.end > self.line_end || self.range.is_none() {
            self.line_end = last_line_end(source, &range);
        }
        self.range = Some(range);
    }

    fn holds(&self, start: usize) -> bool {
        self.range.is_some() && start < self.line_end
    }

    fn take(&mut self) -> Option<Range<usize>> {
        self.range.take()
    }
}
