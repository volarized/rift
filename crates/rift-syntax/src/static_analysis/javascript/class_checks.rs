//! The parts of a source that run only when an `instanceof` found the class.

use rift_error::RiftError;
use tree_sitter::Node;

use super::Kinds;
use crate::extract::{Visited, byte_range};
use crate::static_analysis::{PythonClassCheck, StaticFactsParts};
use crate::{ByteRange, EcmaScriptKeyword, EcmaScriptNodeKind, EcmaScriptToken};

impl Kinds {
    /// Records a loop, whose later parts run again before its earlier ones.
    pub(super) fn record_loop(
        &self,
        element: Node<'_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if self.loops.contains(&element.kind_id()) {
            facts.loops.push(byte_range(element)?);
        }
        Ok(())
    }

    /// Records the parts that run only when `name instanceof Class` is true: the other side
    /// of an `&&`, a branch, or what follows a statement that leaves otherwise.
    pub(super) fn record_class_check(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let mut condition = visited.syntax_element();
        if condition.kind_id() != self.binary
            || condition.has_error()
            || !has_operator(condition, EcmaScriptKeyword::Instanceof.as_str())
        {
            return Ok(());
        }
        let operand = |field| {
            let operand = condition.child_by_field_id(field)?;
            [self.identifier, self.member]
                .contains(&operand.kind_id())
                .then_some(operand)
        };
        let Some((name, annotation)) = operand(self.left).zip(operand(self.right)) else {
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
        // What `condition` is when the check found the class. `!` turns it around.
        let mut found = true;
        let mut parent = visited.parent();
        // Each step ascends within the admitted tree.
        while let Some(current) = parent {
            let around = current.syntax_element();
            match EcmaScriptNodeKind::parse(around.kind()) {
                Some(EcmaScriptNodeKind::ParenthesizedExpression) => {}
                Some(EcmaScriptNodeKind::UnaryExpression)
                    if has_operator(around, EcmaScriptToken::Not.as_str()) =>
                {
                    found = !found;
                }
                // An `&&` is true, and an `||` false, only when both sides are.
                Some(EcmaScriptNodeKind::BinaryExpression)
                    if has_operator(around, joining_operator(found)) =>
                {
                    let right = around.child_by_field_id(self.right);
                    if let Some(right) = right.filter(|right| *right != condition) {
                        hold(condition, byte_range(right)?)?;
                    }
                }
                _ => {
                    for part in parts_that_hold(current, condition, found)? {
                        hold(condition, part)?;
                    }
                    return Ok(());
                }
            }
            condition = around;
            parent = current.parent();
        }
        Ok(())
    }
}

/// The operator that gives `found` only when both of its sides do.
const fn joining_operator(found: bool) -> &'static str {
    if found {
        EcmaScriptNodeKind::LogicalAnd.as_str()
    } else {
        EcmaScriptToken::Or.as_str()
    }
}

fn has_operator(expression: Node<'_>, operator: &str) -> bool {
    expression
        .child_by_field_name("operator")
        .is_some_and(|written| written.kind() == operator)
}

/// The parts of `visited`, and behind it, that run only when its `condition` is `found`.
fn parts_that_hold(
    visited: Visited<'_, '_>,
    condition: Node<'_>,
    found: bool,
) -> Result<Vec<ByteRange>, RiftError> {
    let element = visited.syntax_element();
    if element.child_by_field_name("condition") != Some(condition) {
        return Ok(Vec::new());
    }
    let kind = EcmaScriptNodeKind::parse(element.kind());
    let mut parts = Vec::new();
    match kind {
        Some(EcmaScriptNodeKind::WhileStatement) if found => {
            parts.extend(element.child_by_field_name("body").map(byte_range));
        }
        Some(EcmaScriptNodeKind::IfStatement | EcmaScriptNodeKind::TernaryExpression) => {
            let consequence = element.child_by_field_name("consequence");
            let alternative = element.child_by_field_name("alternative");
            let (holding, other) = if found {
                (consequence, alternative)
            } else {
                (alternative, consequence)
            };
            parts.extend(holding.map(byte_range));
            let block = visited
                .parent()
                .map(Visited::syntax_element)
                .filter(|block| {
                    matches!(
                        EcmaScriptNodeKind::parse(block.kind()),
                        Some(EcmaScriptNodeKind::Program | EcmaScriptNodeKind::StatementBlock)
                    )
                });
            if kind == Some(EcmaScriptNodeKind::IfStatement)
                && other.is_some_and(leaves)
                && let Some(block) = block
            {
                parts.push(Ok(ByteRange {
                    start: byte_range(element)?.end,
                    end: byte_range(block)?.end,
                }));
            }
        }
        _ => {}
    }
    parts.into_iter().collect()
}

/// Whether nothing behind `statement` runs after it.
fn leaves(statement: Node<'_>) -> bool {
    let mut current = Some(statement);
    // Each step descends within the admitted syntax depth.
    while let Some(statement) = current {
        match EcmaScriptNodeKind::parse(statement.kind()) {
            Some(EcmaScriptNodeKind::ElseClause | EcmaScriptNodeKind::StatementBlock) => {
                let mut cursor = statement.walk();
                current = statement
                    .named_children(&mut cursor)
                    .filter(|child| !child.is_extra())
                    .last();
            }
            Some(
                EcmaScriptNodeKind::ReturnStatement
                | EcmaScriptNodeKind::ThrowStatement
                | EcmaScriptNodeKind::BreakStatement
                | EcmaScriptNodeKind::ContinueStatement,
            ) => return true,
            _ => return false,
        }
    }
    false
}
