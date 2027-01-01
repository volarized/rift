//! The expressions the value of a receiver or of a local comes from.

use rift_error::RiftError;
use tree_sitter::Node;

use super::super::{StaticRustOperand, StaticRustOperator};
use super::{Kinds, StaticFactsParts};
use crate::extract::byte_range;
use crate::{ByteRange, RustOperator};

/// What evaluating an expression gives.
enum Outcome<'tree> {
    /// The value of this expression.
    Value(Node<'tree>),
    /// No value: the expression leaves the block around it.
    Leaves,
}

impl Kinds {
    /// The expression the value of a local comes from, given the one it is initialized with.
    pub(super) fn record_initializer(
        &self,
        value: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<Option<ByteRange>, RiftError> {
        self.record_read_value(value, &self.initializers(), facts)
    }

    const fn initializers(&self) -> [u16; 7] {
        [
            self.call,
            self.identifier,
            self.scoped_identifier,
            self.self_value,
            self.type_identifier,
            self.field_expression,
            self.struct_expression,
        ]
    }

    /// The expression the value of `element` comes from: inside parentheses and blocks, the
    /// one these evaluate to. It is of a kind in `read`, possibly borrowed or behind `?`, or
    /// an `if` or `match` whose branches are recorded with it.
    pub(super) fn record_read_value(
        &self,
        element: Node<'_>,
        read: &[u16],
        facts: &mut StaticFactsParts,
    ) -> Result<Option<ByteRange>, RiftError> {
        let Some(Outcome::Value(value)) = self.outcome(element) else {
            return Ok(None);
        };
        let has_branches = self.has_branches(value);
        // What the parser could not read inside a block or a branch can change its value.
        if (has_branches || value != element) && element.has_error() {
            return Ok(None);
        }
        if has_branches {
            let Some(branches) = self.branch_values(value) else {
                return Ok(None);
            };
            let branches = branches
                .into_iter()
                .map(byte_range)
                .collect::<Result<Vec<_>, _>>()?;
            let value = byte_range(value)?;
            facts.rust_branch_values.push((value, branches));
            return Ok(Some(value));
        }
        self.is_read(value, read)
            .then(|| byte_range(value))
            .transpose()
    }

    /// Records an operator that a type can implement, with the expressions its operands have
    /// their values from. No project type implements one for a literal on the left.
    pub(super) fn record_operation(
        &self,
        element: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if element.has_error() {
            return Ok(());
        }
        let is_in_front = element.kind_id() == self.values.operations[0];
        let (token, left) = if is_in_front {
            (element.child(0), only_child(element))
        } else {
            let [token, left] =
                [self.values.operator, self.left].map(|field| element.child_by_field_id(field));
            (token, left)
        };
        let Some((token, left)) = token.zip(left) else {
            return Ok(());
        };
        let Some(written) = source.get(token.byte_range()) else {
            return Ok(());
        };
        let has_method = if is_in_front {
            RustOperator::in_front(written).is_some_and(|operator| operator != RustOperator::Deref)
        } else {
            RustOperator::between(written).is_some()
        };
        if !has_method {
            return Ok(());
        }
        let Some(left) = self.operand(left, source)? else {
            return Ok(());
        };
        let right = match element.child_by_field_id(self.right) {
            None => StaticRustOperand::Absent,
            Some(right) if self.values.literals.contains(&right.kind_id()) => {
                StaticRustOperand::Literal
            }
            Some(right) => match self.operand(right, source)? {
                Some(value) => StaticRustOperand::Value { value },
                None => StaticRustOperand::Unread,
            },
        };
        facts.rust_operators.push(StaticRustOperator {
            token: byte_range(token)?,
            left,
            right,
        });
        Ok(())
    }

    /// The expression an operand has its value from, with the `*` in front of it.
    fn operand(&self, element: Node<'_>, source: &str) -> Result<Option<ByteRange>, RiftError> {
        let Some(Outcome::Value(value)) = self.outcome(element) else {
            return Ok(None);
        };
        let is_dereferenced = value.kind_id() == self.values.operations[0]
            && value
                .child(0)
                .and_then(|token| source.get(token.byte_range()))
                .is_some_and(|token| RustOperator::in_front(token) == Some(RustOperator::Deref));
        let read = if is_dereferenced {
            only_child(value)
        } else {
            Some(value)
        };
        read.is_some_and(|read| self.is_read(read, &self.initializers()))
            .then(|| byte_range(value))
            .transpose()
    }

    fn has_branches(&self, element: Node<'_>) -> bool {
        [self.values.if_expression, self.values.match_expression].contains(&element.kind_id())
    }

    /// What `element` evaluates to, without the parentheses and blocks around it.
    fn outcome<'tree>(&self, mut element: Node<'tree>) -> Option<Outcome<'tree>> {
        // Each step enters one child, bounded by the captured syntax depth.
        loop {
            let kind = element.kind_id();
            if element.is_missing() {
                return None;
            }
            if self.values.jumps.contains(&kind) {
                return Some(Outcome::Leaves);
            }
            element = if kind == self.values.parenthesized || kind == self.values.unsafe_block {
                only_child(element)?
            } else if kind == self.scopes[1] {
                match self.block_outcome(element)? {
                    Outcome::Value(value) => value,
                    Outcome::Leaves => return Some(Outcome::Leaves),
                }
            } else {
                return Some(Outcome::Value(element));
            };
        }
    }

    /// The last expression of a block. A labeled block also has the values its `break`
    /// expressions give, and an attribute can take the last expression away.
    fn block_outcome<'tree>(&self, block: Node<'tree>) -> Option<Outcome<'tree>> {
        let mut cursor = block.walk();
        let mut previous = None;
        let mut last = None;
        for child in block.named_children(&mut cursor) {
            if child.kind_id() == self.values.label {
                return None;
            }
            if !child.is_extra() {
                previous = last.replace(child);
            }
        }
        let last = last?;
        if previous.is_some_and(|previous| previous.kind_id() == self.attribute) {
            return None;
        }
        if last.kind_id() != self.expression_statement {
            return Some(Outcome::Value(last));
        }
        let expression = only_child(last)?;
        if self.values.jumps.contains(&expression.kind_id()) {
            return Some(Outcome::Leaves);
        }
        // A semicolon after the expression drops its value.
        (last.child_count() == 1).then_some(Outcome::Value(expression))
    }

    /// The expressions the branches of an `if` or `match` expression take their values from,
    /// without the branches that leave it. `None` when any other branch has a value nothing
    /// is read from.
    fn branch_values<'tree>(&self, element: Node<'tree>) -> Option<Vec<Node<'tree>>> {
        let read = self.initializers();
        let mut values = Vec::new();
        let mut pending = vec![element];
        // Each step takes one branch of the captured syntax tree, and none twice.
        while let Some(branch) = pending.pop() {
            let Outcome::Value(value) = self.outcome(branch)? else {
                continue;
            };
            if value.kind_id() == self.values.if_expression {
                pending.push(value.child_by_field_id(self.consequence)?);
                // Without an `else` the expression has no value.
                pending.push(only_child(
                    value.child_by_field_id(self.values.alternative)?,
                )?);
            } else if value.kind_id() == self.values.match_expression {
                self.push_arms(value, &mut pending)?;
            } else if self.is_read(value, &read) {
                values.push(value);
            } else {
                return None;
            }
        }
        (!values.is_empty()).then_some(values)
    }

    fn push_arms<'tree>(&self, element: Node<'tree>, pending: &mut Vec<Node<'tree>>) -> Option<()> {
        let body = element.child_by_field_id(self.body)?;
        let mut cursor = body.walk();
        for arm in body.named_children(&mut cursor) {
            if arm.kind_id() == self.values.match_arm {
                pending.push(arm.child_by_field_id(self.value)?);
            }
        }
        Some(())
    }

    /// Whether `element` is an expression of a kind in `read`, possibly borrowed or behind `?`.
    fn is_read(&self, mut element: Node<'_>, read: &[u16]) -> bool {
        // Each step enters one child, bounded by the captured syntax depth.
        loop {
            let kind = element.kind_id();
            let inner = if kind == self.values.borrow {
                self.borrowed(element)
            } else if kind == self.values.tried || kind == self.values.parenthesized {
                only_child(element)
            } else {
                return !element.is_missing() && read.contains(&kind);
            };
            let Some(inner) = inner else {
                return false;
            };
            element = inner;
        }
    }

    /// The operand of `&` or `&mut`. `&raw const` and `&raw mut` make a pointer.
    fn borrowed<'tree>(&self, element: Node<'tree>) -> Option<Node<'tree>> {
        let value = element.child_by_field_id(self.value)?;
        let after = element.child(1)?;
        (after == value || after.kind_id() == self.mutable_specifier).then_some(value)
    }
}

/// The one named child of `element` that is no comment.
fn only_child(element: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = element.walk();
    let mut children = element
        .named_children(&mut cursor)
        .filter(|child| !child.is_extra());
    let child = children.next()?;
    children.next().is_none().then_some(child)
}
