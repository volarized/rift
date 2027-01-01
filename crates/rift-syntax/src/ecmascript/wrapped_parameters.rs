//! Names of written JavaScript defaulted and rest parameters.

use tree_sitter::Node;

use crate::EcmaScriptNodeKind;
use crate::{ByteRange, SyntaxSymbol, extract};

pub(super) fn declared_name(parameter: Node<'_>) -> Option<Node<'_>> {
    let (name, scope) = written_parameter(parameter)?;
    accepted_owner(scope.kind()).then_some(name)
}

pub(super) fn arrow_parameter_name(parameter: Node<'_>) -> Option<Node<'_>> {
    let (name, scope) = written_parameter(parameter)?;
    direct_arrow_holder(scope)?;
    Some(name)
}

pub(crate) fn arrow_body_with_wrapped_parameters(scope: Node<'_>) -> Option<Node<'_>> {
    direct_arrow_holder(scope)?;
    let parameters = scope.child_by_field_name("parameters")?;
    let mut cursor = parameters.walk();
    parameters
        .named_children(&mut cursor)
        .any(|parameter| written_parameter(parameter).is_some())
        .then(|| scope.child_by_field_name("body"))
        .flatten()
}

fn written_parameter(parameter: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    let name = match EcmaScriptNodeKind::parse(parameter.kind()) {
        Some(EcmaScriptNodeKind::AssignmentPattern) => parameter.child_by_field_name("left"),
        Some(EcmaScriptNodeKind::RestPattern) => parameter.named_child(0),
        _ => None,
    }?;
    if parameter.has_error()
        || name.kind() != EcmaScriptNodeKind::Identifier.as_str()
        || name.is_missing()
    {
        return None;
    }
    let list = parameter.parent()?;
    let scope = list.parent()?;
    if list.kind() != EcmaScriptNodeKind::FormalParameters.as_str()
        || scope.child_by_field_name("parameters") != Some(list)
        || scope.child_by_field_name("body").is_none()
    {
        return None;
    }
    Some((name, scope))
}

fn direct_arrow_holder(scope: Node<'_>) -> Option<Node<'_>> {
    if scope.kind() != EcmaScriptNodeKind::ArrowFunction.as_str() || scope.has_error() {
        return None;
    }
    let holder = scope.parent()?;
    (holder.kind() == EcmaScriptNodeKind::VariableDeclarator.as_str()
        && holder.child_by_field_name("value") == Some(scope)
        && holder.child_by_field_name("name").is_some_and(|name| {
            name.kind() == EcmaScriptNodeKind::Identifier.as_str() && !name.is_missing()
        }))
    .then_some(holder)
}

pub(super) fn arrow_binding_scope(
    root: Node<'_>,
    owner: &SyntaxSymbol,
    name: ByteRange,
) -> Option<ByteRange> {
    if owner.syntax_element_kind != Some(EcmaScriptNodeKind::VariableDeclarator.as_str()) {
        return None;
    }
    let start = usize::try_from(name.start).ok()?;
    let end = usize::try_from(name.end).ok()?;
    let identifier = root.named_descendant_for_byte_range(start, end)?;
    let (written, scope) = written_parameter(identifier.parent()?)?;
    let holder = direct_arrow_holder(scope)?;
    if start >= end
        || written != identifier
        || identifier.byte_range() != (start..end)
        || extract::byte_range(holder).ok()? != owner.item_range
        || extract::byte_range(holder.child_by_field_name("name")?).ok()? != owner.name_range?
    {
        return None;
    }
    extract::byte_range(scope).ok()
}

pub(super) fn accepted_owner(kind: &str) -> bool {
    matches!(
        EcmaScriptNodeKind::parse(kind),
        Some(
            EcmaScriptNodeKind::FunctionDeclaration
                | EcmaScriptNodeKind::GeneratorFunctionDeclaration
                | EcmaScriptNodeKind::MethodDefinition
                | EcmaScriptNodeKind::FunctionExpression
                | EcmaScriptNodeKind::GeneratorFunction
                | EcmaScriptNodeKind::ArrowFunction
        )
    )
}

/// Names in patterns enter the scope of the function that writes the pattern.
pub(super) fn destructured_name<'tree>(
    mut visited: extract::Visited<'_, 'tree>,
    typed: bool,
) -> Option<Node<'tree>> {
    let name = visited.syntax_element();
    if !matches!(
        EcmaScriptNodeKind::parse(name.kind()),
        Some(
            EcmaScriptNodeKind::Identifier | EcmaScriptNodeKind::ShorthandPropertyIdentifierPattern
        )
    ) || name.is_missing()
    {
        return None;
    }
    let mut inside_pattern = false;
    if let Some(outer) = visited.outer()
        && matches!(
            EcmaScriptNodeKind::parse(outer.syntax_element().kind()),
            Some(EcmaScriptNodeKind::ObjectPattern | EcmaScriptNodeKind::ArrayPattern)
        )
    {
        visited = outer;
        inside_pattern = true;
    }
    while let Some(outer) = visited.parent() {
        let current = visited.syntax_element();
        let parent = outer.syntax_element();
        match EcmaScriptNodeKind::parse(parent.kind()) {
            Some(EcmaScriptNodeKind::ObjectPattern | EcmaScriptNodeKind::ArrayPattern) => {
                inside_pattern = true;
            }
            Some(EcmaScriptNodeKind::RequiredParameter | EcmaScriptNodeKind::OptionalParameter)
                if typed && parent.child_by_field_name("pattern") == Some(current) => {}
            Some(EcmaScriptNodeKind::PairPattern)
                if parent.child_by_field_name("value") == Some(current) => {}
            Some(
                EcmaScriptNodeKind::AssignmentPattern | EcmaScriptNodeKind::ObjectAssignmentPattern,
            ) if parent.child_by_field_name("left") == Some(current) => {}
            Some(EcmaScriptNodeKind::RestPattern) if parent.named_child(0) == Some(current) => {}
            Some(EcmaScriptNodeKind::FormalParameters)
                if inside_pattern && !current.has_error() =>
            {
                let owner = outer.parent()?.syntax_element();
                return (accepted_owner(owner.kind())
                    && owner.child_by_field_name("parameters") == Some(parent)
                    && owner.child_by_field_name("body").is_some())
                .then_some(name);
            }
            _ => return None,
        }
        visited = outer;
    }
    None
}
