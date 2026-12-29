//! The values a Python function without a return annotation returns.

use rift_error::RiftError;
use tree_sitter::{Language, Node};

use super::return_flow::{Flow, FlowKinds};
use crate::PythonNodeKind;
use crate::extract::byte_range;
use crate::static_analysis::{PythonReturn, StaticFactsParts, field, kind};

pub(super) struct ReturnKinds {
    parenthesized: u16,
    none: u16,
    /// Makes the function a generator, whose call gives no value it returns.
    yielded: u16,
    /// The expressions whose class a lookup can read.
    values: [u16; 3],
    /// What holds statements or expressions of its own.
    nested: [u16; 3],
    body: u16,
    flow: FlowKinds,
}

impl ReturnKinds {
    pub(super) fn new(grammar: &Language) -> Self {
        let id = |name: PythonNodeKind| kind(grammar, name.as_str());
        Self {
            parenthesized: id(PythonNodeKind::ParenthesizedExpression),
            none: id(PythonNodeKind::None),
            yielded: id(PythonNodeKind::Yield),
            values: [
                id(PythonNodeKind::Identifier),
                id(PythonNodeKind::Attribute),
                id(PythonNodeKind::Call),
            ],
            nested: [
                id(PythonNodeKind::FunctionDefinition),
                id(PythonNodeKind::ClassDefinition),
                id(PythonNodeKind::Lambda),
            ],
            body: field(grammar, "body"),
            flow: FlowKinds::new(grammar),
        }
    }

    /// Records what `function` returns, when each of its values has a class a lookup can read.
    pub(super) fn record(
        &self,
        function: Node<'_>,
        name: Node<'_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        // The call of an async function gives a coroutine.
        if is_async(function) || function.has_error() {
            return Ok(());
        }
        let name = byte_range(name)?;
        for value in self.returned(function, source).unwrap_or_default() {
            facts.python_returns.push(PythonReturn {
                function: name,
                value: byte_range(value)?,
            });
        }
        Ok(())
    }

    /// Whether a call of `function` gives a coroutine. That of an async generator gives none.
    pub(super) fn is_coroutine(&self, function: Node<'_>) -> bool {
        let Some(body) = function
            .child_by_field_id(self.body)
            .filter(|_| is_async(function))
        else {
            return false;
        };
        let mut pending = vec![body];
        // Each element is visited once, within the provider's syntax element bound.
        while let Some(element) = pending.pop() {
            if element.kind_id() == self.yielded {
                return false;
            }
            self.run_with(element, |part| pending.push(part));
        }
        true
    }

    /// The parts of `element` that run when the function around it does: all of them, but not
    /// the body of a definition.
    fn run_with<'tree>(&self, element: Node<'tree>, mut each: impl FnMut(Node<'tree>)) {
        let is_nested = self.nested.contains(&element.kind_id());
        let body = element.child_by_field_id(self.body).filter(|_| is_nested);
        let mut cursor = element.walk();
        for part in element.named_children(&mut cursor) {
            if body.is_none_or(|body| body.id() != part.id()) {
                each(part);
            }
        }
    }

    /// The values in the order they are written, without `None`. A `return` of any other
    /// expression leaves the result of the function unknown.
    fn returned<'tree>(&self, function: Node<'tree>, source: &str) -> Option<Vec<Node<'tree>>> {
        let mut flow = Flow::default();
        let mut pending = vec![(function.child_by_field_id(self.body)?, None)];
        // Each element is visited once, within the provider's syntax element bound.
        while let Some((element, around)) = pending.pop() {
            if element.kind_id() == self.yielded {
                return None;
            }
            let around = flow.add(&self.flow, (element, around), source);
            let first = pending.len();
            self.run_with(element, |part| pending.push((part, around)));
            pending[first..].reverse();
        }
        let returns = flow.returns(|statement| {
            let value = self.value(statement);
            value.is_some_and(|value| value.kind_id() != self.none)
        })?;
        let values = returns
            .into_iter()
            .filter_map(|statement| self.value(statement));
        let values = values.collect::<Vec<_>>();
        let is_known = values
            .iter()
            .all(|value| self.values.contains(&value.kind_id()));
        is_known.then_some(values)
    }

    /// The expression a `return` gives, without the parentheses around it.
    fn value<'tree>(&self, statement: Node<'tree>) -> Option<Node<'tree>> {
        let mut value = expression(statement)?;
        while value.kind_id() == self.parenthesized {
            value = expression(value)?;
        }
        Some(value)
    }
}

/// Whether `async` starts the statement.
pub(super) fn is_async(statement: Node<'_>) -> bool {
    let first = statement.child(0);
    first.is_some_and(|first| PythonNodeKind::Async.matches(first.kind()))
}

/// The first expression `element` holds.
pub(super) fn expression(element: Node<'_>) -> Option<Node<'_>> {
    let mut cursor = element.walk();
    element
        .named_children(&mut cursor)
        .find(|child| !child.is_extra())
}
