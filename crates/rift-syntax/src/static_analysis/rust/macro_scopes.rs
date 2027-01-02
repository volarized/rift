//! Authored macro declarations, calls and possible changes to their textual scopes.

use rift_error::RiftError;
use tree_sitter::Node;

use super::Kinds;
use crate::extract::{Visited, byte_range};
use crate::static_analysis::{
    RustPreludeMacros, StaticFactsParts, StaticRustMacroBarrier, StaticRustMacroCall,
    StaticRustMacroDefinition,
};

impl Kinds {
    pub(super) fn record_textual_macro_definition(
        &self,
        visited: Visited<'_, '_>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let item = visited.syntax_element();
        if let Some(scope) = self.macro_scope(visited)
            && let Some(name) = item
                .child_by_field_id(self.name)
                .filter(|name| !name.is_missing())
        {
            facts
                .rust_macro_definitions
                .push(StaticRustMacroDefinition {
                    name: byte_range(name)?,
                    item: byte_range(item)?,
                    scope: self.static_scope(scope)?,
                });
        }
        Ok(())
    }

    pub(super) fn record_macro_invocation<'source>(
        &self,
        visited: Visited<'_, '_>,
        source: &'source str,
        facts: &mut StaticFactsParts,
        budget: &mut crate::provider::RowBudget,
        macros: &mut super::Macros<'source>,
    ) -> Result<(), RiftError> {
        let invocation = visited.syntax_element();
        // An opaque item or standalone statement can introduce a later binding.
        let statement = visited
            .parent()
            .filter(|parent| parent.syntax_element().kind_id() == self.expression_statement)
            .unwrap_or(visited);
        self.record_macro_scope_barrier(statement, true, RustPreludeMacros::NONE, facts)?;

        let range = byte_range(invocation)?;
        let Some(path) = invocation.child_by_field_id(self.macro_name) else {
            facts.unsupported_bindings.push(range);
            return Ok(());
        };
        if path.is_missing() {
            facts.unsupported_bindings.push(range);
            return Ok(());
        }
        let (calls, name) = if path.kind_id() == self.scoped_identifier
            && let Some(root) = path.child_by_field_id(self.path)
            && source
                .get(root.byte_range())
                .is_some_and(|text| crate::RustKeyword::Crate.matches(text))
            && let Some(name) = path.child_by_field_id(self.name)
            && !name.is_missing()
        {
            (&mut facts.rust_root_macro_calls, name)
        } else {
            // An unproved qualifier must never match a local definition by its tail.
            (&mut facts.rust_textual_macro_calls, path)
        };
        let mut cursor = invocation.walk();
        let tree = invocation
            .named_children(&mut cursor)
            .find(|child| child.kind_id() == crate::RustGrammarSyntaxKind::TokenTree.id())
            .filter(|tree| {
                tree.children(&mut tree.walk()).any(|child| {
                    !child.is_extra()
                        && child.start_byte() > tree.start_byte()
                        && child.end_byte() < tree.end_byte()
                })
            });
        let index = calls.len();
        calls.push(StaticRustMacroCall {
            range,
            name: byte_range(name)?,
            arguments: tree.map(byte_range).transpose()?,
            expressions: RustPreludeMacros::NONE,
        });
        let spelling = source.get(path.byte_range()).unwrap_or_default();
        let required = if let Some(tree) = tree {
            self.expression_arguments((spelling, tree), source, facts, budget, macros)?
        } else {
            super::macro_arguments::expression_macro(spelling).map(|(_, required)| required)
        };
        if let Some(required) = required {
            // Nested invocations follow the outer call in the same table.
            facts.rust_textual_macro_calls[index].expressions = required;
        } else {
            facts.unsupported_bindings.push(range);
        }
        Ok(())
    }

    /// Records an item with unknown macro effects. `expands` tells whether the
    /// item can also write items or bindings into its scope; `prelude` holds the
    /// prelude macros that keep it from expanding.
    pub(super) fn record_macro_scope_barrier(
        &self,
        visited: Visited<'_, '_>,
        expands: bool,
        prelude: RustPreludeMacros,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if let Some(scope) = self.macro_scope(visited) {
            facts.rust_macro_barriers.push(StaticRustMacroBarrier {
                item: byte_range(visited.syntax_element())?,
                macro_use: None,
                scope: self.static_scope(scope)?,
                block: scope.kind_id() == self.scopes[1],
                expands,
                prelude,
            });
        }
        Ok(())
    }

    pub(super) fn record_macro_attribute_barrier(
        &self,
        attribute: Visited<'_, '_>,
        attributed_item: Node<'_>,
        macro_use: Option<crate::ByteRange>,
        expands: bool,
        prelude: RustPreludeMacros,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        if attribute.syntax_element().kind_id() == self.inner_attribute {
            if let Some(module) = attribute
                .parent()
                .and_then(Visited::parent)
                .filter(|module| module.syntax_element().kind_id() == self.local_type_items[2])
            {
                self.record_macro_scope_barrier(module, expands, prelude, facts)?;
            }
        } else if let Some(scope) = self.macro_scope(attribute) {
            facts.rust_macro_barriers.push(StaticRustMacroBarrier {
                item: byte_range(attributed_item)?,
                macro_use,
                scope: self.static_scope(scope)?,
                block: scope.kind_id() == self.scopes[1],
                expands,
                prelude,
            });
        }
        Ok(())
    }

    /// The static place of a scope node: the source file carries no range, so an edit
    /// elsewhere in the file leaves its rows equal.
    pub(super) fn static_scope(
        &self,
        scope: Node<'_>,
    ) -> Result<crate::document::ScopeRange, RiftError> {
        Ok(if scope.kind_id() == self.scopes[0] || scope.is_error() {
            crate::document::ScopeRange::File
        } else {
            crate::document::ScopeRange::Inner(byte_range(scope)?)
        })
    }

    fn macro_scope<'tree>(&self, visited: Visited<'_, 'tree>) -> Option<Node<'tree>> {
        visited
            .parent()
            .map(Visited::syntax_element)
            .filter(|scope| self.scopes.contains(&scope.kind_id()))
    }
}
