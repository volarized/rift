//! Python class checks that establish a receiver in a bounded source range.

use rift_error::RiftError;
use tree_sitter::{Language, Node};

use crate::extract::{Visited, byte_range};
use crate::static_analysis::{PythonClassCheck, StaticFactsParts, field, kind};
use crate::{ByteRange, PythonBuiltin, PythonNodeKind};

pub(super) struct TypeGuards {
    statement: u16,
    elif: u16,
    repeated: u16,
    conditional: u16,
    assertion: u16,
    matched: u16,
    case: u16,
    pattern: u16,
    as_pattern: u16,
    class_pattern: u16,
    subject: u16,
    call: u16,
    negative: u16,
    boolean: u16,
    comparison: u16,
    none: u16,
    parenthesized: u16,
    /// The statements after which the rest of a block does not run.
    leaves: [u16; 4],
    names: [u16; 2],
    condition: u16,
    consequence: u16,
    body: u16,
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
            matched: id(PythonNodeKind::MatchStatement),
            case: id(PythonNodeKind::CaseClause),
            pattern: id(PythonNodeKind::CasePattern),
            as_pattern: id(PythonNodeKind::AsPattern),
            class_pattern: id(PythonNodeKind::ClassPattern),
            subject: field("subject"),
            call: id(PythonNodeKind::Call),
            negative: id(PythonNodeKind::NotOperator),
            boolean: id(PythonNodeKind::BooleanOperator),
            comparison: id(PythonNodeKind::ComparisonOperator),
            none: id(PythonNodeKind::None),
            parenthesized: id(PythonNodeKind::ParenthesizedExpression),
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
        if statement.kind_id() == self.case {
            return self.record_class_pattern(visited, facts);
        }
        if statement.kind_id() != self.statement {
            return Ok(());
        }
        self.record_non_none(statement, facts)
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
        let mut hold = |condition: Node<'_>, holds: ByteRange| {
            if holds.start < holds.end {
                let condition = byte_range(condition)?;
                facts.class_checks.push(PythonClassCheck {
                    name,
                    annotation,
                    condition,
                    holds,
                });
            }
            Ok::<_, RiftError>(())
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
                    hold(condition, byte_range(right)?)?;
                }
            } else if kind != self.parenthesized {
                if let Some(holds) = self.part_that_holds(current, condition, found)? {
                    hold(condition, holds)?;
                }
                return Ok(());
            }
            condition = around;
            parent = current.parent();
        }
        Ok(())
    }

    /// Records that the guard and the body of `case K():` run only when the matched name held
    /// the class, and the same for the name behind `case K() as name`.
    fn record_class_pattern(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let clause = visited.syntax_element();
        // Patterns with a comma behind them match a sequence.
        let pattern = clause.named_child(0).filter(|pattern| {
            let behind = pattern.next_sibling();
            pattern.kind_id() == self.pattern
                && !pattern.has_error()
                && behind.is_some_and(|behind| !PythonNodeKind::Comma.matches(behind.kind()))
        });
        let body = clause.child_by_field_id(self.consequence);
        let Some((pattern, body)) = pattern.zip(body) else {
            return Ok(());
        };
        let Some((class, bound)) = self.class_pattern(pattern) else {
            return Ok(());
        };
        let holds = behind(pattern, body)?;
        let mut hold = |name: Node<'_>, start: Node<'_>| {
            facts.class_checks.push(PythonClassCheck {
                name: byte_range(name)?,
                annotation: byte_range(class)?,
                // An earlier case can bind the name before this one is tried.
                condition: ByteRange {
                    start: byte_range(start)?.start,
                    end: holds.start,
                },
                holds,
            });
            Ok::<_, RiftError>(())
        };
        if let Some(name) = bound {
            hold(name, pattern)?;
        }
        let statement = visited.parent().and_then(Visited::parent);
        let subject = statement
            .map(Visited::syntax_element)
            .filter(|statement| statement.kind_id() == self.matched)
            .and_then(|statement| statement.child_by_field_id(self.subject));
        if let Some(subject) = subject.filter(|subject| {
            let behind = subject.next_sibling();
            subject.kind_id() == self.names[0]
                && behind.is_some_and(|behind| !PythonNodeKind::Comma.matches(behind.kind()))
        }) {
            hold(subject, subject)?;
        }
        Ok(())
    }

    /// The class of `K()` or of `K() as name`, and that name.
    fn class_pattern<'tree>(
        &self,
        pattern: Node<'tree>,
    ) -> Option<(Node<'tree>, Option<Node<'tree>>)> {
        let mut inner = pattern.named_child(0)?;
        let mut name = None;
        if inner.kind_id() == self.as_pattern {
            name = inner
                .named_child(1)
                .filter(|name| name.kind_id() == self.names[0]);
            inner = inner.named_child(0)?.named_child(0)?;
        }
        (inner.kind_id() == self.class_pattern)
            .then(|| inner.named_child(0))?
            .map(|class| (class, name))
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
