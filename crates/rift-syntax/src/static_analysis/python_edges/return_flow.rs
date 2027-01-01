//! Which `return` statements of a Python function can give its result.
//!
//! A statement behind one that always leaves never runs, and a `finally` that leaves the
//! function or a loop, or that does not end, drops the value on its way out. Where the
//! statements alone do not tell whether a `return` runs, no result is stated.

use tree_sitter::{Language, Node};

use crate::PythonNodeKind;
use crate::static_analysis::{field, kind};

/// Whether some place in a function is reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reached {
    Yes,
    No,
    /// The statements do not tell: a context manager can end an exception, and a condition
    /// can be a constant.
    Unknown,
}

impl Reached {
    /// Behind this place and `next`, one after the other.
    const fn then(self, next: Self) -> Self {
        match (self, next) {
            (Self::No, _) | (_, Self::No) => Self::No,
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            (Self::Yes, Self::Yes) => Self::Yes,
        }
    }

    /// Behind this place or `other`, of which one runs.
    const fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::Yes, _) | (_, Self::Yes) => Self::Yes,
            (Self::No, Self::No) => Self::No,
            (Self::Unknown | Self::No, Self::Unknown | Self::No) => Self::Unknown,
        }
    }

    const fn unless_known(self) -> Self {
        match self {
            Self::Yes => Self::Yes,
            Self::No | Self::Unknown => Self::Unknown,
        }
    }
}

/// What a statement, or a part of one, does to the order in which code runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Part {
    Block,
    If,
    Elif,
    Else,
    For,
    While,
    Try,
    Except,
    Finally,
    With,
    Match,
    Case,
    Return,
    Raise,
    Continue,
    Break,
}

const PARTS: [(PythonNodeKind, Part); 16] = [
    (PythonNodeKind::Block, Part::Block),
    (PythonNodeKind::IfStatement, Part::If),
    (PythonNodeKind::ElifClause, Part::Elif),
    (PythonNodeKind::ElseClause, Part::Else),
    (PythonNodeKind::ForStatement, Part::For),
    (PythonNodeKind::WhileStatement, Part::While),
    (PythonNodeKind::TryStatement, Part::Try),
    (PythonNodeKind::ExceptClause, Part::Except),
    (PythonNodeKind::FinallyClause, Part::Finally),
    (PythonNodeKind::WithStatement, Part::With),
    (PythonNodeKind::MatchStatement, Part::Match),
    (PythonNodeKind::CaseClause, Part::Case),
    (PythonNodeKind::ReturnStatement, Part::Return),
    (PythonNodeKind::RaiseStatement, Part::Raise),
    (PythonNodeKind::ContinueStatement, Part::Continue),
    (PythonNodeKind::BreakStatement, Part::Break),
];

/// A condition that no name decides, or not alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Constant {
    True,
    Other,
}

pub(super) struct FlowKinds {
    parts: [(u16, Part); PARTS.len()],
    is_true: u16,
    integer: u16,
    /// What joins conditions to one: `and`, `or` and `not`.
    joined: [u16; 2],
    name: u16,
    parenthesized: u16,
    pattern: u16,
    /// A pattern that gives what it takes a name.
    named: u16,
    dotted_name: u16,
    condition: u16,
    guard: u16,
}

impl FlowKinds {
    pub(super) fn new(grammar: &Language) -> Self {
        let id = |name: PythonNodeKind| kind(grammar, name.as_str());
        Self {
            parts: PARTS.map(|(name, part)| (id(name), part)),
            is_true: id(PythonNodeKind::True),
            integer: id(PythonNodeKind::Integer),
            joined: [
                id(PythonNodeKind::BooleanOperator),
                id(PythonNodeKind::NotOperator),
            ],
            name: id(PythonNodeKind::Identifier),
            parenthesized: id(PythonNodeKind::ParenthesizedExpression),
            pattern: id(PythonNodeKind::CasePattern),
            named: id(PythonNodeKind::AsPattern),
            dotted_name: id(PythonNodeKind::DottedName),
            condition: field(grammar, "condition"),
            guard: field(grammar, "guard"),
        }
    }

    fn part(&self, kind: u16) -> Option<Part> {
        let mut parts = self.parts.iter();
        parts.find_map(|(id, part)| (*id == kind).then_some(*part))
    }

    /// The constant that decides whether a part of `statement` runs.
    fn constant(&self, statement: Node<'_>, source: &str) -> Option<Constant> {
        let mut condition = match statement.child_by_field_id(self.condition) {
            Some(condition) => condition,
            None => super::returns::expression(statement.child_by_field_id(self.guard)?)?,
        };
        // Each step descends within the admitted tree.
        while condition.kind_id() == self.parenthesized {
            condition = super::returns::expression(condition)?;
        }
        let kind = condition.kind_id();
        let is_one = kind == self.integer && source.get(condition.byte_range()) == Some("1");
        if is_one || kind == self.is_true {
            return Some(Constant::True);
        }
        self.has_constant(condition).then_some(Constant::Other)
    }

    /// Whether `condition`, or one that `and`, `or` or `not` takes in it, reads no name.
    fn has_constant(&self, condition: Node<'_>) -> bool {
        let mut pending = vec![condition];
        // Each element of the condition is visited once here and once for its names.
        while let Some(condition) = pending.pop() {
            let kind = condition.kind_id();
            if kind == self.parenthesized || self.joined.contains(&kind) {
                let mut cursor = condition.walk();
                let parts = condition.named_children(&mut cursor);
                pending.extend(parts.filter(|part| !part.is_extra()));
            } else if !self.reads_name(condition) {
                return true;
            }
        }
        false
    }

    fn reads_name(&self, condition: Node<'_>) -> bool {
        let mut pending = vec![condition];
        while let Some(element) = pending.pop() {
            if element.kind_id() == self.name {
                return true;
            }
            let mut cursor = element.walk();
            pending.extend(element.named_children(&mut cursor));
        }
        false
    }

    /// Whether a `case` takes every value: `case _` and `case name`, without a condition.
    fn takes_all(&self, clause: Node<'_>) -> bool {
        let mut cursor = clause.walk();
        let mut patterns = clause
            .named_children(&mut cursor)
            .filter(|child| child.kind_id() == self.pattern);
        let (Some(pattern), None) = (patterns.next(), patterns.next()) else {
            return false;
        };
        let mut written = pattern.named_child(0);
        // Each step descends within the admitted tree, from `case _ as name` to the `_`.
        while let Some(named) = written.filter(|written| written.kind_id() == self.named)
            && let Some(inner) = named.named_child(0)
        {
            written = inner.named_child(0);
        }
        clause.child_by_field_id(self.guard).is_none()
            && written.is_none_or(|written| {
                written.kind_id() == self.dotted_name && written.named_child_count() == 1
            })
    }
}

struct Element<'tree> {
    node: Node<'tree>,
    part: Part,
    /// The place of the element around this one.
    around: Option<usize>,
    constant: Option<Constant>,
    takes_all: bool,
}

/// What the parts of one element say about the place behind it.
#[derive(Clone, Copy)]
struct Parts {
    /// Behind all parts that run one after the other.
    all: Reached,
    /// Behind any one of the parts of which one runs.
    any: Option<Reached>,
    /// Behind the `finally` of a `try`.
    last: Reached,
    /// Whether one of the parts of which one runs takes every other case.
    takes_rest: bool,
    /// Whether a condition of an `if`, an `elif` or a `case` is a constant.
    has_constant: bool,
    /// Whether a `break` in the body of this loop is reached and leaves it.
    left: Reached,
    /// Whether a `break` for the loop around is reached in the parts that run one after the
    /// other, and in the ones of which one runs.
    breaks: [Reached; 2],
}

/// What a function gives where the statements tell it.
pub(super) struct Returns<'tree> {
    /// The `return` statements that give a value.
    pub(super) values: Vec<Node<'tree>>,
    /// Whether the end of the function or a `return` without a value is reached. A function
    /// that only raises gives nothing at all.
    pub(super) is_none: bool,
}

/// The statements of one function that decide what runs, each behind the one around it.
#[derive(Default)]
pub(super) struct Flow<'tree>(Vec<Element<'tree>>);

impl<'tree> Flow<'tree> {
    /// Adds `node` when it decides what runs, and gives the element its children are in.
    pub(super) fn add(
        &mut self,
        kinds: &FlowKinds,
        (node, around): (Node<'tree>, Option<usize>),
        source: &str,
    ) -> Option<usize> {
        let Some(part) = kinds.part(node.kind_id()) else {
            return around;
        };
        self.0.push(Element {
            node,
            part,
            around,
            constant: kinds.constant(node, source),
            takes_all: part == Part::Case && kinds.takes_all(node),
        });
        self.0.len().checked_sub(1)
    }

    /// The `return` statements that give the result of the function. `None` when a `finally`
    /// can drop a value, or when the statements do not tell whether a `return` runs that
    /// `is_value` holds for.
    pub(super) fn returns(&self, is_value: impl Fn(Node<'tree>) -> bool) -> Option<Returns<'tree>> {
        let (behind, has_constant) = self.behind();
        // The first element is the body of the function.
        let mut is_none = behind.first() == Some(&Reached::Yes);
        let mut reached = Vec::<Reached>::with_capacity(self.0.len());
        // What is reached behind the parts of each element so far.
        let mut so_far = Vec::<Reached>::with_capacity(self.0.len());
        let mut finals = Vec::<Option<usize>>::with_capacity(self.0.len());
        let mut values = Vec::new();
        for (at, element) in self.0.iter().enumerate() {
            let mut here = Reached::Yes;
            let mut last = None;
            if let Some(around) = element.around {
                let follows = self.follows(element, around);
                here = if self.is_never_else(element, around) {
                    Reached::No
                } else if follows {
                    so_far[around]
                } else {
                    reached[around]
                };
                if has_constant[around] {
                    here = here.then(Reached::Unknown);
                }
                if follows {
                    so_far[around] = so_far[around].then(behind[at]);
                }
                last = finals[around];
            }
            reached.push(here);
            so_far.push(here);
            finals.push(if element.part == Part::Finally {
                Some(at)
            } else {
                last
            });
            if here == Reached::No {
                continue;
            }
            // A `finally` that does not end drops the value as well, as with a `raise`.
            let is_endless = element.part == Part::Finally && behind[at] != Reached::Yes;
            if is_endless || last.is_some_and(|last| self.leaves(at, last)) {
                return None;
            }
            if element.part != Part::Return {
                continue;
            }
            if !is_value(element.node) {
                is_none |= here == Reached::Yes;
            } else if here == Reached::Unknown {
                return None;
            } else {
                values.push(element.node);
            }
        }
        Some(Returns { values, is_none })
    }

    /// Whether `element` is the `else` of a loop `around` it that has no end of its own.
    fn is_never_else(&self, element: &Element<'_>, around: usize) -> bool {
        let around = &self.0[around];
        element.part == Part::Else
            && around.part == Part::While
            && around.constant == Some(Constant::True)
    }

    /// Whether `element` runs behind the parts of `around` that stand before it.
    fn follows(&self, element: &Element<'_>, around: usize) -> bool {
        match self.0[around].part {
            Part::Block => element.part != Part::Case,
            Part::Try => matches!(element.part, Part::Block | Part::Else),
            _ => false,
        }
    }

    /// Whether the statement at `at` leaves the `finally` at `last`, which is around it.
    fn leaves(&self, at: usize, last: usize) -> bool {
        match self.0[at].part {
            Part::Return => true,
            Part::Break | Part::Continue => self.loop_around(at).is_none_or(|around| around < last),
            _ => false,
        }
    }

    /// The loop a `break` or `continue` at `at` belongs to. That in the `else` of a loop
    /// belongs to the next one.
    fn loop_around(&self, at: usize) -> Option<usize> {
        let mut inner = at;
        // Each step ascends to an element that stands before.
        while let Some(around) = self.0[inner].around {
            let is_loop = matches!(self.0[around].part, Part::For | Part::While);
            if is_loop && self.0[inner].part != Part::Else {
                return Some(around);
            }
            inner = around;
        }
        None
    }

    /// Whether the place behind each element is reached when the element is, and whether a
    /// constant decides which of its parts run.
    fn behind(&self) -> (Vec<Reached>, Vec<bool>) {
        let none = Parts {
            all: Reached::Yes,
            any: None,
            last: Reached::Yes,
            takes_rest: false,
            has_constant: false,
            left: Reached::No,
            breaks: [Reached::No; 2],
        };
        let mut parts = vec![none; self.0.len()];
        let mut behind = vec![Reached::Yes; self.0.len()];
        // The parts of an element stand behind it, so each one is known before the element.
        for (at, element) in self.0.iter().enumerate().rev() {
            behind[at] = element.behind(parts[at]);
            parts[at].has_constant |= match element.part {
                Part::If => element.constant.is_some(),
                Part::While => element.constant == Some(Constant::Other),
                _ => false,
            };
            if let Some(around) = element.around {
                let breaks = element.breaks(parts[at]);
                let follows = self.follows(element, around);
                let part = self.0[around].part;
                parts[around].add_breaks((element.part, part), follows, (breaks, behind[at]));
                parts[around].add(element, part, behind[at]);
            }
        }
        let has_constant = parts.iter().map(|parts| parts.has_constant).collect();
        (behind, has_constant)
    }
}

impl Parts {
    /// Adds what is `behind` the part `element` of an element that is `around` it.
    fn add(&mut self, element: &Element<'_>, around: Part, behind: Reached) {
        match (around, element.part) {
            (Part::For | Part::While, Part::Block) => return,
            (Part::Try, Part::Finally) => {
                self.last = behind;
                return;
            }
            (Part::If, _) | (Part::Try, Part::Except) | (_, Part::Case) => {
                self.any = Some(self.any.map_or(behind, |any| any.or(behind)));
                self.takes_rest |= element.part == Part::Else || element.takes_all;
                self.has_constant |= element.constant.is_some();
            }
            _ => {}
        }
        if around != Part::Try || element.part != Part::Except {
            self.all = self.all.then(behind);
        }
    }

    /// Adds whether a `break` for the loop around `part`, a part of `around`, is reached in it.
    /// The parts are added from the last to the first.
    fn add_breaks(
        &mut self,
        (part, around): (Part, Part),
        follows: bool,
        (breaks, behind): (Reached, Reached),
    ) {
        let [next, one] = &mut self.breaks;
        if matches!(around, Part::For | Part::While) && part == Part::Block {
            self.left = breaks;
        } else if follows {
            *next = breaks.or(behind.then(*next));
        } else {
            *one = one.or(breaks);
        }
    }

    /// Behind the one part that runs.
    fn one(self) -> Reached {
        match self.any {
            Some(any) if self.takes_rest => any,
            _ => Reached::Yes,
        }
    }
}

impl Element<'_> {
    /// Whether a `break` for the loop around this element is reached in it.
    fn breaks(&self, parts: Parts) -> Reached {
        let [next, one] = parts.breaks;
        let breaks = next.or(one);
        match self.part {
            Part::Break => Reached::Yes,
            // The `else` of a loop without an end does not run.
            Part::While if self.constant == Some(Constant::True) => Reached::No,
            _ if parts.has_constant => breaks.then(Reached::Unknown),
            _ => breaks,
        }
    }

    /// Whether the place behind this element is reached when the element is.
    fn behind(&self, parts: Parts) -> Reached {
        match self.part {
            Part::Return | Part::Raise | Part::Continue | Part::Break => Reached::No,
            Part::If | Part::Block if self.constant.is_some() || parts.has_constant => {
                parts.all.unless_known()
            }
            Part::If => parts.one(),
            Part::Block if parts.any.is_some() => parts.one(),
            Part::While if self.constant == Some(Constant::True) => parts.left,
            Part::While if self.constant.is_some() => Reached::Unknown,
            // A context manager can end what an exception began.
            Part::With => parts.all.unless_known(),
            Part::Try => {
                let handled = parts.any.map_or(parts.all, |any| parts.all.or(any));
                handled.then(parts.last)
            }
            // Without a `break`, a loop ends in its `else`.
            Part::For | Part::While => parts.all.or(parts.left),
            Part::Block
            | Part::Elif
            | Part::Else
            | Part::Except
            | Part::Finally
            | Part::Match
            | Part::Case => parts.all,
        }
    }
}
