//! Python expressions that get their value from their operands.

use rift_error::RiftError;
use tree_sitter::{Language, Node};

use super::returns::{expression, is_async};
use crate::extract::{Visited, byte_range};
use crate::static_analysis::{
    PythonOperation, PythonOperationKind, PythonPosition, StaticFactsParts, field, kind,
};
use crate::{ByteRange, PythonKeyword, PythonNodeKind};

pub(super) struct OperationKinds {
    parenthesized: u16,
    named: u16,
    awaited: u16,
    conditional: u16,
    none: u16,
    subscript: u16,
    slice: u16,
    /// Indexes that are numbers: `0`, `-1` and `i + 1`.
    numbers: [u16; 3],
    non_integer: [u16; 2],
    power: u16,
    /// What holds the name behind `as` of a `with` statement, from the inside.
    entered: [u16; 5],
    call: u16,
    attribute: u16,
    object: u16,
    /// Displays that write out the parts a target unpacks.
    displays: [u16; 3],
    starred: u16,
    value: u16,
    /// The expressions a lookup reads by their text.
    plain: [u16; 3],
}

/// The expressions an operation gets its value from.
type Operands<'tree> = [Option<Node<'tree>>; 2];

impl OperationKinds {
    pub(super) fn new(grammar: &Language) -> Self {
        let id = |name: PythonNodeKind| kind(grammar, name.as_str());
        let (call, attribute) = (id(PythonNodeKind::Call), id(PythonNodeKind::Attribute));
        Self {
            parenthesized: id(PythonNodeKind::ParenthesizedExpression),
            named: id(PythonNodeKind::NamedExpression),
            awaited: id(PythonNodeKind::Await),
            conditional: id(PythonNodeKind::ConditionalExpression),
            none: id(PythonNodeKind::None),
            subscript: id(PythonNodeKind::Subscript),
            slice: id(PythonNodeKind::Slice),
            numbers: [
                id(PythonNodeKind::Integer),
                id(PythonNodeKind::UnaryOperator),
                id(PythonNodeKind::BinaryOperator),
            ],
            non_integer: [PythonKeyword::Divide, PythonKeyword::MatrixMultiply]
                .map(|term| grammar.id_for_node_kind(term.as_str(), false)),
            power: grammar.id_for_node_kind(PythonKeyword::Power.as_str(), false),
            entered: [
                id(PythonNodeKind::AsPatternTarget),
                id(PythonNodeKind::AsPattern),
                id(PythonNodeKind::WithItem),
                id(PythonNodeKind::WithClause),
                id(PythonNodeKind::WithStatement),
            ],
            call,
            attribute,
            object: field(grammar, "object"),
            displays: [
                id(PythonNodeKind::ExpressionList),
                id(PythonNodeKind::Tuple),
                id(PythonNodeKind::List),
            ],
            starred: id(PythonNodeKind::ListSplat),
            value: field(grammar, "value"),
            plain: [id(PythonNodeKind::Identifier), attribute, call],
        }
    }

    /// Records the operations `value` consists of, down to names, attributes and calls.
    /// Returns whether a lookup can read the value.
    pub(super) fn record(
        &self,
        value: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<bool, RiftError> {
        let is_plain = self.is_plain(value);
        let first = facts.python_operations.len();
        let mut pending = vec![value];
        // Each step descends within the admitted tree.
        while let Some(value) = pending.pop() {
            if self.is_plain(value) {
                pending.extend(self.object(value));
                continue;
            }
            let Some((kind, operands)) = self.operation(value)? else {
                // Nothing tells the value of a part, so nothing tells that of the whole.
                facts.python_operations.truncate(first);
                return Ok(is_plain);
            };
            let range = byte_range(value)?;
            facts
                .python_operations
                .push(PythonOperation { range, kind });
            pending.extend(operands.into_iter().flatten());
        }
        Ok(true)
    }

    /// Whether a lookup reads the expression by its text, without a row.
    pub(super) fn is_plain(&self, value: Node<'_>) -> bool {
        self.plain.contains(&value.kind_id())
    }

    pub(super) fn is_display(&self, value: Node<'_>) -> bool {
        self.displays.contains(&value.kind_id())
    }

    /// The expression that `display` writes at `position`, when it writes each part out.
    pub(super) fn displayed<'tree>(
        &self,
        display: Node<'tree>,
        position: PythonPosition,
    ) -> Option<Node<'tree>> {
        let mut cursor = display.walk();
        let parts = display
            .named_children(&mut cursor)
            .filter(|part| !part.is_extra())
            .collect::<Vec<_>>();
        let is_written_out = !display.has_error()
            && u32::try_from(parts.len()) == Ok(position.count)
            && parts.iter().all(|part| part.kind_id() != self.starred);
        let index = usize::try_from(position.index).ok()?;
        parts.get(index).copied().filter(|_| is_written_out)
    }

    /// Records what `name` holds when a `with` statement binds it alone. Returns the expression
    /// that gives it.
    pub(super) fn entered(
        &self,
        name: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<Option<ByteRange>, RiftError> {
        let mut around = [name.syntax_element(); 5];
        let mut current = name;
        for (holder, kind) in around.iter_mut().zip(self.entered) {
            let Some(parent) = current.parent() else {
                return Ok(None);
            };
            if parent.syntax_element().kind_id() != kind {
                return Ok(None);
            }
            *holder = parent.syntax_element();
            current = parent;
        }
        let [_, pattern, _, _, statement] = around;
        let Some(context) = expression(pattern).filter(|_| !pattern.has_error()) else {
            return Ok(None);
        };
        if !self.record(context, facts)? {
            return Ok(None);
        }
        let range = byte_range(pattern)?;
        let kind = PythonOperationKind::Entered {
            context: byte_range(context)?,
            is_async: is_async(statement),
        };
        facts
            .python_operations
            .push(PythonOperation { range, kind });
        Ok(Some(range))
    }

    /// What an attribute, through any others, is read from, unless that is a name or a call.
    fn object<'tree>(&self, value: Node<'tree>) -> Option<Node<'tree>> {
        let mut object = value;
        while object.kind_id() == self.attribute {
            object = object.child_by_field_id(self.object)?;
        }
        (!self.is_plain(object)).then_some(object)
    }

    /// How `value` gets its value, and the operands it gets it from.
    fn operation<'tree>(
        &self,
        value: Node<'tree>,
    ) -> Result<Option<(PythonOperationKind, Operands<'tree>)>, RiftError> {
        if value.has_error() {
            return Ok(None);
        }
        let kind = value.kind_id();
        if kind == self.parenthesized || kind == self.named {
            let operand = if kind == self.named {
                value.child_by_field_id(self.value)
            } else {
                expression(value)
            };
            let Some(operand) = operand else {
                return Ok(None);
            };
            let range = byte_range(operand)?;
            let kind = PythonOperationKind::Same { operand: range };
            return Ok(Some((kind, [Some(operand), None])));
        }
        if self.numbers.contains(&kind) {
            return self.number(value);
        }
        if kind == self.conditional {
            return self.either(value);
        }
        if kind == self.subscript {
            return self.indexed(value);
        }
        if kind == self.awaited
            && let Some(call) = self
                .inside(value)
                .filter(|call| call.kind_id() == self.call)
        {
            let range = byte_range(call)?;
            let kind = PythonOperationKind::Await { call: range };
            return Ok(Some((kind, [Some(call), None])));
        }
        Ok(None)
    }

    /// Arithmetic establishes an integer only through its own integer operands.
    fn number<'tree>(
        &self,
        value: Node<'tree>,
    ) -> Result<Option<(PythonOperationKind, Operands<'tree>)>, RiftError> {
        let mut cursor = value.walk();
        let mut parts = value
            .named_children(&mut cursor)
            .filter(|part| !part.is_extra());
        let first = parts.next();
        let second = parts.next();
        let mut cursor = value.walk();
        let integer = value.children(&mut cursor).all(|part| {
            !self.non_integer.contains(&part.kind_id())
                && (part.kind_id() != self.power
                    || second.is_some_and(|right| right.kind_id() == self.numbers[0]))
        });
        let kind = PythonOperationKind::Number {
            first: first.map(byte_range).transpose()?,
            second: second.map(byte_range).transpose()?,
            integer,
        };
        Ok(Some((kind, [first, second])))
    }

    /// The element that `container[index]` gives. A slice gives another container.
    fn indexed<'tree>(
        &self,
        value: Node<'tree>,
    ) -> Result<Option<(PythonOperationKind, Operands<'tree>)>, RiftError> {
        let mut cursor = value.walk();
        let mut parts = value
            .named_children(&mut cursor)
            .filter(|part| !part.is_extra());
        let (Some(container), Some(index), None) = (parts.next(), parts.next(), parts.next())
        else {
            return Ok(None);
        };
        if index.kind_id() == self.slice {
            return Ok(None);
        }
        let kind = PythonOperationKind::Indexed {
            container: byte_range(container)?,
            index: byte_range(index)?,
            is_number: self.numbers.contains(&index.kind_id()),
        };
        Ok(Some((kind, [Some(container), None])))
    }

    /// The value of `one if condition else other`. A side that is `None` has no member, so the
    /// other side is what a member is read from.
    fn either<'tree>(
        &self,
        value: Node<'tree>,
    ) -> Result<Option<(PythonOperationKind, Operands<'tree>)>, RiftError> {
        let mut cursor = value.walk();
        let mut parts = value
            .named_children(&mut cursor)
            .filter(|part| !part.is_extra());
        let (Some(first), Some(second)) = (parts.next(), parts.nth(1)) else {
            return Ok(None);
        };
        let is_none = |side: Node<'_>| side.kind_id() == self.none;
        Ok(match (is_none(first), is_none(second)) {
            (true, true) => None,
            (false, false) => {
                let kind = PythonOperationKind::Either {
                    first: byte_range(first)?,
                    second: byte_range(second)?,
                };
                Some((kind, [Some(first), Some(second)]))
            }
            (first_is_none, _) => {
                let side = if first_is_none { second } else { first };
                let operand = byte_range(side)?;
                Some((PythonOperationKind::Same { operand }, [Some(side), None]))
            }
        })
    }

    /// The first expression `element` holds, without the parentheses around it.
    fn inside<'tree>(&self, element: Node<'tree>) -> Option<Node<'tree>> {
        let mut inner = expression(element)?;
        while inner.kind_id() == self.parenthesized {
            inner = expression(inner)?;
        }
        Some(inner)
    }
}
