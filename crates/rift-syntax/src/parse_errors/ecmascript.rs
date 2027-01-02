//! Header errors that leave a named ECMAScript declaration intact.

use crate::EcmaScriptNodeKind as Kind;
use std::num::NonZeroU16;
use tree_sitter::Node;

/// Errors within closed parameters or the return type do not change the declared name.
/// JavaScript has no return-type field, so its parser retains that annotation as an
/// error between the closed parameters and the body.
pub(super) fn recovered(child: Node<'_>, declaration: Node<'_>, parameters: NonZeroU16) -> bool {
    if declaration
        .child_by_field_name("name")
        .or_else(|| {
            let parent = declaration.parent()?;
            (parent.child_by_field_name("value") == Some(declaration))
                .then(|| parent.child_by_field_name("name"))
                .flatten()
        })
        .is_none_or(|name| name.has_error() || name.is_missing())
    {
        return false;
    }
    let Some(parameters) = declaration.child_by_field_id(parameters.get()) else {
        return false;
    };
    if !closed_parameters(parameters) {
        return false;
    }
    if child == parameters {
        return true;
    }
    if declaration.child_by_field_name("return_type") == Some(child) {
        return balanced(child);
    }
    let Some(body) = declaration.child_by_field_name("body") else {
        return false;
    };
    child.is_error()
        && child.start_byte() >= parameters.end_byte()
        && child.end_byte() <= body.start_byte()
        && child
            .child(0)
            .is_some_and(|first| Kind::Colon.matches(first.kind()))
        && balanced(child)
}

fn closed_parameters(parameters: Node<'_>) -> bool {
    parameters
        .child(0)
        .is_some_and(|first| Kind::OpenParen.matches(first.kind()) && !first.is_missing())
        && parameters
            .child_count()
            .checked_sub(1)
            .and_then(|last| parameters.child(last))
            .is_some_and(|last| Kind::CloseParen.matches(last.kind()) && !last.is_missing())
        && balanced(parameters)
}

/// Reads grammar tokens in source order. Unclosed delimiters and declarations swallowed
/// into the header keep the parser's refusal. Strings and comments are grammar nodes,
/// so punctuation in their contents does not act as a delimiter.
fn balanced(element: Node<'_>) -> bool {
    let mut cursor = element.walk();
    let mut expected = Vec::new();
    loop {
        let node = cursor.node();
        let kind = Kind::parse(node.kind());
        if matches!(
            kind,
            Some(
                Kind::FunctionDeclaration
                    | Kind::GeneratorFunctionDeclaration
                    | Kind::ClassDeclaration
                    | Kind::ExportStatement
                    | Kind::LexicalDeclaration
                    | Kind::VariableDeclaration
                    | Kind::InterfaceDeclaration
                    | Kind::TypeAliasDeclaration
            )
        ) {
            return false;
        }
        if cursor.goto_first_child() {
            continue;
        }
        let closing = match kind {
            Some(Kind::OpenParen) => Some(Kind::CloseParen),
            Some(Kind::OpenBracket) => Some(Kind::CloseBracket),
            Some(Kind::OpenBrace) => Some(Kind::CloseBrace),
            Some(Kind::LessThan | Kind::CloseAngle)
                if node
                    .parent()
                    .is_some_and(|parent| Kind::BinaryExpression.matches(parent.kind())) =>
            {
                None
            }
            Some(Kind::LessThan) => Some(Kind::CloseAngle),
            Some(Kind::CloseParen | Kind::CloseBracket | Kind::CloseBrace | Kind::CloseAngle) => {
                if node.is_missing() || expected.pop() != kind {
                    return false;
                }
                None
            }
            _ => None,
        };
        if let Some(closing) = closing {
            if node.is_missing() {
                return false;
            }
            expected.push(closing);
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return expected.is_empty();
            }
        }
    }
}
