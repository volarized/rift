//! Python class checks that establish a receiver in a bounded source range.

use rift_error::RiftError;
use tree_sitter::{Language, Node};

use crate::extract::{Visited, byte_range};
use crate::static_analysis::{
    PythonClassCheck, StaticBinding, StaticBindingKind, StaticFactsParts, field, kind,
};
use crate::{ByteRange, PythonBuiltin, PythonKeyword, PythonNodeKind};

pub(super) struct TypeGuards {
    statement: u16,
    elif: u16,
    repeated: u16,
    conditional: u16,
    assertion: u16,
    call: u16,
    negative: u16,
    boolean: u16,
    comparison: u16,
    none: u16,
    parenthesized: u16,
    returns: [u16; 2],
    /// The statements after which the rest of a block does not run.
    leaves: [u16; 4],
    names: [u16; 2],
    condition: u16,
    consequence: u16,
    body: u16,
    alternative: u16,
    argument: u16,
    left: u16,
    right: u16,
    operator: u16,
    comparison_operators: u16,
    function: u16,
    arguments: u16,
}

impl TypeGuards {
    pub(super) fn new(grammar: &Language) -> Self {
        let id = |name: PythonNodeKind| kind(grammar, name.as_str());
        let field = |name| field(grammar, name);
        Self {
            statement: id(PythonNodeKind::IfStatement),
            elif: id(PythonNodeKind::ElifClause),
            repeated: id(PythonNodeKind::WhileStatement),
            conditional: id(PythonNodeKind::ConditionalExpression),
            assertion: id(PythonNodeKind::AssertStatement),
            call: id(PythonNodeKind::Call),
            negative: id(PythonNodeKind::NotOperator),
            boolean: id(PythonNodeKind::BooleanOperator),
            comparison: id(PythonNodeKind::ComparisonOperator),
            none: id(PythonNodeKind::None),
            parenthesized: id(PythonNodeKind::ParenthesizedExpression),
            returns: [
                id(PythonNodeKind::ReturnStatement),
                id(PythonNodeKind::RaiseStatement),
            ],
            leaves: [
                id(PythonNodeKind::ReturnStatement),
                id(PythonNodeKind::RaiseStatement),
                id(PythonNodeKind::ContinueStatement),
                id(PythonNodeKind::BreakStatement),
            ],
            names: [
                id(PythonNodeKind::Identifier),
                id(PythonNodeKind::Attribute),
            ],
            condition: field("condition"),
            consequence: field("consequence"),
            body: field("body"),
            alternative: field("alternative"),
            argument: field("argument"),
            left: field("left"),
            right: field("right"),
            operator: field("operator"),
            comparison_operators: field("operators"),
            function: field("function"),
            arguments: field("arguments"),
        }
    }

    pub(super) fn record(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let statement = visited.syntax_element();
        if statement.kind_id() == self.call {
            return self.record_class_check(visited, source, facts);
        }
        if statement.kind_id() != self.statement {
            return Ok(());
        }
        self.record_non_none(statement, facts)?;
        let Some((name, annotation, scope)) = self.guard(visited, source) else {
            return Ok(());
        };
        facts.bindings.push(StaticBinding {
            name: byte_range(name)?,
            scope: ByteRange {
                start: byte_range(name)?.start,
                end: byte_range(scope)?.end,
            },
            available_from: byte_range(statement)?.end,
            kind: StaticBindingKind::PythonGuard {
                annotation: byte_range(annotation)?,
            },
        });
        Ok(())
    }

    /// Records the parts that run only when an `isinstance` call found the class: the other
    /// side of an `and`, a branch, or what follows a statement that leaves otherwise.
    fn record_class_check(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let mut condition = visited.syntax_element();
        let Some((name, annotation)) = self
            .checked_class(condition, source)
            .filter(|_| !condition.has_error())
        else {
            return Ok(());
        };
        let (name, annotation) = (byte_range(name)?, byte_range(annotation)?);
        let mut hold = |holds: ByteRange| {
            if holds.start < holds.end {
                facts.class_checks.push(PythonClassCheck {
                    name,
                    annotation,
                    holds,
                });
            }
        };
        // What `condition` is when the call found the class. `not` turns it around.
        let mut found = true;
        let mut parent = visited.parent();
        // Each step ascends within the admitted tree.
        while let Some(current) = parent {
            let around = current.syntax_element();
            let kind = around.kind_id();
            if kind == self.negative {
                found = !found;
            } else if kind == self.boolean {
                // An `and` is true, and an `or` false, only when both sides are.
                let is_and = around
                    .child_by_field_id(self.operator)
                    .is_some_and(|operator| PythonNodeKind::And.matches(operator.kind()));
                if is_and != found {
                    return Ok(());
                }
                if let Some(right) = around
                    .child_by_field_id(self.right)
                    .filter(|right| right.id() != condition.id())
                {
                    hold(byte_range(right)?);
                }
            } else if kind != self.parenthesized {
                if let Some(holds) = self.part_that_holds(current, condition, found)? {
                    hold(holds);
                }
                return Ok(());
            }
            condition = around;
            parent = current.parent();
        }
        Ok(())
    }

    /// The part of `visited`, or behind it, that runs only when its `condition` is `found`.
    fn part_that_holds(
        &self,
        visited: Visited<'_, '_>,
        condition: Node<'_>,
        found: bool,
    ) -> Result<Option<ByteRange>, RiftError> {
        let element = visited.syntax_element();
        let kind = element.kind_id();
        let around = visited.parent().map(Visited::syntax_element);
        if kind == self.conditional || kind == self.assertion {
            let mut cursor = element.walk();
            let parts = element
                .named_children(&mut cursor)
                .filter(|part| !part.is_extra())
                .collect::<Vec<_>>();
            let is_condition = |index: usize| {
                parts
                    .get(index)
                    .is_some_and(|part| part.id() == condition.id())
            };
            if kind == self.conditional {
                let part = parts.get(if found { 0 } else { 2 });
                return part
                    .filter(|_| is_condition(1))
                    .map(|part| byte_range(*part))
                    .transpose();
            }
            return match around.filter(|_| found && is_condition(0)) {
                Some(block) => behind(element, block).map(Some),
                None => Ok(None),
            };
        }
        if element
            .child_by_field_id(self.condition)
            .is_none_or(|own| own.id() != condition.id())
        {
            return Ok(None);
        }
        if kind == self.repeated {
            let body = element.child_by_field_id(self.body).filter(|_| found);
            return body.map(byte_range).transpose();
        }
        if kind != self.statement && kind != self.elif {
            return Ok(None);
        }
        let Some(consequence) = element.child_by_field_id(self.consequence) else {
            return Ok(None);
        };
        if found {
            return byte_range(consequence).map(Some);
        }
        // The later branches run then, and what follows when this one leaves the block.
        let end = if kind == self.statement && !ends_with(consequence, &self.leaves) {
            Some(element)
        } else {
            around
        };
        end.map(|end| behind(consequence, end)).transpose()
    }

    /// Collects the checks that must pass for the if statement's body to run.
    fn record_non_none(
        &self,
        statement: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let condition = statement
            .child_by_field_id(self.condition)
            .filter(|condition| !condition.has_error());
        let body = statement
            .child_by_field_id(self.consequence)
            .filter(|body| body.start_byte() < body.end_byte());
        let Some((condition, body)) = condition.zip(body) else {
            return Ok(());
        };
        let body = byte_range(body)?;
        let mut pending = vec![condition];
        // Each condition is visited once within the provider's syntax element bound.
        while let Some(condition) = pending.pop() {
            if condition.kind_id() == self.parenthesized {
                pending.extend(condition.named_child(0));
            } else if condition.kind_id() == self.boolean
                && condition
                    .child_by_field_id(self.operator)
                    .is_some_and(|operator| PythonNodeKind::And.matches(operator.kind()))
            {
                pending.extend(condition.child_by_field_id(self.right));
                pending.extend(condition.child_by_field_id(self.left));
            } else if let Some(name) = self.non_none(condition).filter(|name| !name.is_missing()) {
                facts.non_none_guards.push((byte_range(name)?, body));
            }
        }
        Ok(())
    }

    /// A name whose truthiness or comparison excludes `None`.
    fn non_none<'tree>(&self, condition: Node<'tree>) -> Option<Node<'tree>> {
        if condition.kind_id() == self.names[0] {
            return Some(condition);
        }
        if condition.kind_id() != self.comparison
            || !PythonNodeKind::IsNot.matches(
                condition
                    .child_by_field_id(self.comparison_operators)?
                    .kind(),
            )
        {
            return None;
        }
        let mut cursor = condition.walk();
        let mut operands = condition
            .named_children(&mut cursor)
            .filter(|operand| !operand.is_extra());
        let (left, right) = (operands.next()?, operands.next()?);
        if operands.next().is_some() {
            return None;
        }
        match (left.kind_id(), right.kind_id()) {
            (name, none) if name == self.names[0] && none == self.none => Some(left),
            (none, name) if name == self.names[0] && none == self.none => Some(right),
            _ => None,
        }
    }

    fn guard<'tree>(
        &self,
        visited: Visited<'_, 'tree>,
        source: &str,
    ) -> Option<(Node<'tree>, Node<'tree>, Node<'tree>)> {
        let statement = visited.syntax_element();
        let mut condition = statement.child_by_field_id(self.condition)?;
        while condition.kind_id() == self.parenthesized || condition.kind_id() == self.boolean {
            condition = if condition.kind_id() == self.boolean {
                let operator = statement_text(condition.child_by_field_id(self.operator)?, source)?;
                if !PythonKeyword::Or.matches(operator) {
                    return None;
                }
                condition.child_by_field_id(self.left)?
            } else {
                condition.named_child(0)?
            };
        }
        if condition.kind_id() != self.negative
            || statement.child_by_field_id(self.alternative).is_some()
        {
            return None;
        }
        let call = condition.child_by_field_id(self.argument)?;
        let (name, annotation) = self.checked_class(call, source)?;
        let body = statement.child_by_field_id(self.consequence)?;
        if !ends_with(body, &self.returns) {
            return None;
        }
        let scope = visited.parent()?.syntax_element();
        Some((name, annotation, scope))
    }

    /// The plain name and the class an `isinstance` call asks for.
    fn checked_class<'tree>(
        &self,
        call: Node<'tree>,
        source: &str,
    ) -> Option<(Node<'tree>, Node<'tree>)> {
        if !PythonBuiltin::Isinstance.matches(statement_text(
            call.child_by_field_id(self.function)?,
            source,
        )?) {
            return None;
        }
        let arguments = call.child_by_field_id(self.arguments)?;
        if arguments.named_child_count() != 2 {
            return None;
        }
        let name = arguments.named_child(0)?;
        let annotation = arguments.named_child(1)?;
        (name.kind_id() == self.names[0] && self.names.contains(&annotation.kind_id()))
            .then_some((name, annotation))
    }
}

/// Whether the last statement of `body` is one of `kinds`.
fn ends_with(body: Node<'_>, kinds: &[u16]) -> bool {
    body.named_child_count()
        .checked_sub(1)
        .and_then(|last| body.named_child(u32::try_from(last).ok()?))
        .is_some_and(|last| kinds.contains(&last.kind_id()))
}

/// What `around` holds behind `element`.
fn behind(element: Node<'_>, around: Node<'_>) -> Result<ByteRange, RiftError> {
    Ok(ByteRange {
        start: byte_range(element)?.end,
        end: byte_range(around)?.end,
    })
}

fn statement_text<'source>(element: Node<'_>, source: &'source str) -> Option<&'source str> {
    source.get(element.byte_range())
}
