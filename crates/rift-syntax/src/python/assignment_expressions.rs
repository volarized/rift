//! Python targets written with an assignment expression.

use std::num::NonZeroU16;
use std::sync::OnceLock;

use tree_sitter::Node;

use super::{DeclarationScope, PythonRules, field_id, kind_id};
use crate::PythonNodeKind;
use crate::extract::{Declaration, Visited};

pub(crate) const KIND: &str = "python_assignment_expression_binding";

struct AssignmentExpressionKinds {
    named: u16,
    identifier: u16,
    function: u16,
    scope_boundary: [u16; 3],
    parenthesized: u16,
    boolean: u16,
    conditionals: [u16; 2],
    expression_statement: u16,
    name: NonZeroU16,
    body: NonZeroU16,
    left: NonZeroU16,
    condition: NonZeroU16,
}

fn kinds() -> &'static AssignmentExpressionKinds {
    static KINDS: OnceLock<AssignmentExpressionKinds> = OnceLock::new();
    KINDS.get_or_init(|| {
        let grammar = tree_sitter_python::LANGUAGE.into();
        let kind = |name: PythonNodeKind| kind_id(&grammar, name.as_str());
        let field = |name| field_id(&grammar, name);
        AssignmentExpressionKinds {
            named: kind(PythonNodeKind::NamedExpression),
            identifier: kind(PythonNodeKind::Identifier),
            function: kind(PythonNodeKind::FunctionDefinition),
            scope_boundary: [
                PythonNodeKind::Lambda,
                PythonNodeKind::ClassDefinition,
                PythonNodeKind::Module,
            ]
            .map(kind),
            parenthesized: kind(PythonNodeKind::ParenthesizedExpression),
            boolean: kind(PythonNodeKind::BooleanOperator),
            conditionals: [PythonNodeKind::IfStatement, PythonNodeKind::WhileStatement].map(kind),
            expression_statement: kind(PythonNodeKind::ExpressionStatement),
            name: field("name"),
            body: field("body"),
            left: field("left"),
            condition: field("condition"),
        }
    })
}

fn named_function(assignment: Node<'_>) -> Option<Node<'_>> {
    let kinds = kinds();
    if assignment.kind_id() != kinds.named || assignment.has_error() {
        return None;
    }
    let mut current = assignment;
    while let Some(parent) = current.parent() {
        if parent.kind_id() == kinds.function {
            let body = parent.child_by_field_id(kinds.body.get())?;
            return (body == current).then_some(parent);
        }
        if kinds.scope_boundary.contains(&parent.kind_id()) {
            break;
        }
        current = parent;
    }
    None
}

pub(super) fn declaration(visited: Visited<'_, '_>, source: &str) -> Option<Declaration> {
    let name = visited.syntax_element();
    let assignment = visited.parent()?.syntax_element();
    let kinds = kinds();
    if assignment.kind_id() != kinds.named
        || name.kind_id() != kinds.identifier
        || assignment.child_by_field_id(kinds.name.get()) != Some(name)
    {
        return None;
    }
    named_function(assignment)?;
    Some(Declaration {
        kind: KIND,
        ..PythonRules::variable(source.get(name.byte_range())?, DeclarationScope::Local)
    })
}

/// A direct function-body statement evaluates this expression before its following reads.
pub(crate) fn direct_owner(assignment: Node<'_>) -> Option<Node<'_>> {
    let owner = named_function(assignment)?;
    let kinds = kinds();
    let body = owner.child_by_field_id(kinds.body.get())?;
    let mut value = assignment;
    loop {
        let parent = value.parent()?;
        let kind = parent.kind_id();
        if kind == kinds.parenthesized
            || (kind == kinds.boolean && parent.child_by_field_id(kinds.left.get()) == Some(value))
        {
            value = parent;
            continue;
        }
        let statement = kind == kinds.expression_statement
            || (kinds.conditionals.contains(&kind)
                && parent.child_by_field_id(kinds.condition.get()) == Some(value));
        return (statement && parent.parent() == Some(body)).then_some(owner);
    }
}
