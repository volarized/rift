//! Authored parameters of named TypeScript types.

use tree_sitter::Node;

use crate::EcmaScriptNodeKind;
use crate::extract::Visited;

#[cfg(test)]
thread_local! {
    pub(super) static OWNER_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn declared_name<'tree>(visited: Visited<'_, 'tree>) -> Option<Node<'tree>> {
    named_owner(visited, structured)
}

pub(super) fn named_owner<'tree>(
    visited: Visited<'_, 'tree>,
    owns_parameter: impl Fn(&str) -> bool,
) -> Option<Node<'tree>> {
    #[cfg(test)]
    OWNER_CHECKS.set(OWNER_CHECKS.get() + 1);
    let parameter = visited.syntax_element();
    if parameter.kind() != EcmaScriptNodeKind::TypeParameter.as_str() || parameter.has_error() {
        return None;
    }
    let list = visited.parent()?.syntax_element();
    let owner = list.parent()?;
    if owner.child_by_field_name("type_parameters") != Some(list) || !owns_parameter(owner.kind()) {
        return None;
    }
    parameter.child_by_field_name("name").filter(|name| {
        name.kind() == EcmaScriptNodeKind::TypeIdentifier.as_str() && !name.is_missing()
    })
}

pub(super) fn structured(kind: &str) -> bool {
    matches!(
        EcmaScriptNodeKind::parse(kind),
        Some(
            EcmaScriptNodeKind::AbstractClassDeclaration
                | EcmaScriptNodeKind::ClassDeclaration
                | EcmaScriptNodeKind::InterfaceDeclaration
                | EcmaScriptNodeKind::TypeAliasDeclaration
        )
    )
}

pub(super) fn method(kind: &str) -> bool {
    matches!(
        EcmaScriptNodeKind::parse(kind),
        Some(
            EcmaScriptNodeKind::MethodDefinition
                | EcmaScriptNodeKind::MethodSignature
                | EcmaScriptNodeKind::AbstractMethodSignature
        )
    )
}

pub(super) fn function(kind: &str) -> bool {
    kind == EcmaScriptNodeKind::FunctionDeclaration.as_str()
}

/// A named function's declaration signature, including overloads.
pub(super) fn declared_signature(kind: &str) -> bool {
    kind == EcmaScriptNodeKind::FunctionSignature.as_str()
}

/// The inferred name and the true branch that can use it.
pub(crate) fn inferred_name_and_branch(node: Node<'_>) -> Option<(Node<'_>, Node<'_>)> {
    if node.kind() != EcmaScriptNodeKind::InferType.as_str() || node.has_error() {
        return None;
    }
    let name = node.named_child(0).filter(|name| {
        name.kind() == EcmaScriptNodeKind::TypeIdentifier.as_str() && !name.is_missing()
    })?;
    let mut contained = node;
    while let Some(parent) = contained.parent() {
        if parent.kind() == EcmaScriptNodeKind::ConditionalType.as_str() {
            if parent.child_by_field_name("right") != Some(contained) || parent.has_error() {
                return None;
            }
            let branch = parent.child_by_field_name("consequence")?;
            return (!branch.is_missing()).then_some((name, branch));
        }
        contained = parent;
    }
    None
}
