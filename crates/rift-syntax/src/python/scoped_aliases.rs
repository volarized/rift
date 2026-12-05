//! Authored names bound by context managers and exception handlers.

use std::{num::NonZeroU16, sync::OnceLock};

use tree_sitter::Node;

use crate::extract::{Declaration, Visited};

use super::{DeclarationScope, PythonRules, field_id, kind_id};

pub(crate) const KIND: &str = "python_scoped_alias";

struct Kinds {
    identifier: u16,
    owner_scopes: [u16; 3],
    as_pattern: u16,
    as_target: u16,
    targets: [u16; 4],
    with_item: u16,
    with_clause: u16,
    with_statement: u16,
    handler: u16,
    try_statement: u16,
    block: u16,
    alias: NonZeroU16,
    value: NonZeroU16,
    body: NonZeroU16,
}

fn kinds() -> &'static Kinds {
    static KINDS: OnceLock<Kinds> = OnceLock::new();
    KINDS.get_or_init(|| {
        let grammar = tree_sitter_python::LANGUAGE.into();
        let id = |kind| kind_id(&grammar, kind);
        let field = |name| field_id(&grammar, name);
        Kinds {
            identifier: id("identifier"),
            owner_scopes: ["function_definition", "class_definition", "module"].map(id),
            as_pattern: id("as_pattern"),
            as_target: id("as_pattern_target"),
            targets: ["tuple", "list", "list_splat", "parenthesized_expression"].map(id),
            with_item: id("with_item"),
            with_clause: id("with_clause"),
            with_statement: id("with_statement"),
            handler: id("except_clause"),
            try_statement: id("try_statement"),
            block: id("block"),
            alias: field("alias"),
            value: field("value"),
            body: field("body"),
        }
    })
}

enum Clause<'walk, 'tree> {
    Context(Visited<'walk, 'tree>),
    Handler(Visited<'walk, 'tree>),
}

impl<'walk, 'tree> Clause<'walk, 'tree> {
    fn statement_and_body(self) -> Option<(Visited<'walk, 'tree>, Node<'tree>)> {
        let kinds = kinds();
        let (statement, body) = match self {
            Self::Context(item) => {
                let clause = item.parent()?;
                let statement = clause.parent()?;
                let node = statement.syntax_element();
                if clause.syntax_element().kind_id() != kinds.with_clause
                    || node.kind_id() != kinds.with_statement
                {
                    return None;
                }
                (statement, node.child_by_field_id(kinds.body.get())?)
            }
            Self::Handler(handler) => {
                let statement = handler.parent()?;
                if statement.syntax_element().kind_id() != kinds.try_statement {
                    return None;
                }
                let node = handler.syntax_element();
                let mut cursor = node.walk();
                let body = node
                    .named_children(&mut cursor)
                    .find(|child| child.kind_id() == kinds.block)?;
                (statement, body)
            }
        };
        (!statement.syntax_element().has_error()).then_some((statement, body))
    }
}

fn clause<'walk, 'tree>(name: Visited<'walk, 'tree>) -> Option<Clause<'walk, 'tree>> {
    let kinds = kinds();
    let token = name.syntax_element();
    if token.kind_id() != kinds.identifier {
        return None;
    }
    let mut target = name;
    loop {
        let holder = target.parent()?;
        let node = holder.syntax_element();
        if node.kind_id() == kinds.handler && target.syntax_element() == token {
            return (node.child_by_field_id(kinds.alias.get()) == Some(token))
                .then_some(Clause::Handler(holder));
        }
        if node.kind_id() == kinds.as_target {
            let pattern = holder.parent()?;
            let pattern_node = pattern.syntax_element();
            if pattern_node.kind_id() != kinds.as_pattern
                || pattern_node.child_by_field_id(kinds.alias.get()) != Some(node)
            {
                return None;
            }
            let owner = pattern.parent()?;
            let owner_node = owner.syntax_element();
            if owner_node.child_by_field_id(kinds.value.get()) != Some(pattern_node) {
                return None;
            }
            return if owner_node.kind_id() == kinds.with_item {
                Some(Clause::Context(owner))
            } else if owner_node.kind_id() == kinds.handler && target.syntax_element() == token {
                Some(Clause::Handler(owner))
            } else {
                None
            };
        }
        if !kinds.targets.contains(&node.kind_id()) {
            return None;
        }
        target = holder;
    }
}

pub(super) fn declaration(name: Visited<'_, '_>, source: &str) -> Option<Declaration> {
    let (statement, _) = clause(name)?.statement_and_body()?;
    let kinds = kinds();
    let mut owner = statement.parent()?;
    while !kinds
        .owner_scopes
        .contains(&owner.syntax_element().kind_id())
    {
        owner = owner.parent()?;
    }
    if owner.syntax_element().kind_id() != kinds.owner_scopes[0] {
        return None;
    }
    Some(Declaration {
        kind: KIND,
        ..PythonRules::variable(
            source.get(name.syntax_element().byte_range())?,
            DeclarationScope::Local,
        )
    })
}

/// The authored suite in which this alias holds its item or exception.
pub(crate) fn body<'tree>(name: Visited<'_, 'tree>) -> Option<Node<'tree>> {
    clause(name)?.statement_and_body().map(|(_, body)| body)
}
