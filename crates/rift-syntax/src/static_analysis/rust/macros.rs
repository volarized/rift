//! Bindings proved by simple local declarative macro rules.

use std::collections::BTreeMap;

use rift_error::RiftError;
use tree_sitter::Node;

use super::{Kinds, RustPreludeMacros, StaticBindingKind, StaticFactsParts, binding, enclosing};
use crate::extract::{Visited, byte_range};
use crate::static_analysis::vector_capacity;
use crate::{ByteRange, RustGrammarSyntaxKind as K, RustKeyword};

#[derive(Default)]
pub(in crate::static_analysis) struct Macros<'source> {
    pub(super) argument_depth: usize,
    definitions: BTreeMap<&'source str, Vec<Definition>>,
    pub(in crate::static_analysis) rows: MacroRows,
}

/// The prelude macros each item replaces, in the order of the walk.
#[derive(Debug, Clone, Default)]
pub(in crate::static_analysis) struct MacroRows {
    /// By an import or a local macro definition.
    shadowed: Vec<RustPreludeMacros>,
    /// By a crate-root `extern crate` item, in every file.
    crate_shadowed: Vec<RustPreludeMacros>,
}

crate::extract::row_lists! {
    MacroRows { shadowed, crate_shadowed } values {}
}

impl MacroRows {
    pub(in crate::static_analysis) fn retained_bytes(&self) -> usize {
        vector_capacity(&self.shadowed) + vector_capacity(&self.crate_shadowed)
    }
}

impl Macros<'_> {
    /// Records that the file brings `name` into scope.
    ///
    /// Attribute shadowing is file-wide and based on the written name. External glob imports,
    /// nonstandard `#[macro_use] extern crate`, possibly with the attribute under
    /// `cfg_attr`, and body-less `#[macro_use] mod` items shadow every prelude name.
    /// Standard crate imports and `super`/`self`/`crate` globs are exempt. The latter
    /// are safe only for modules defined in this file, whose named imports and
    /// definitions are tracked separately. Macros that reach the file from other files
    /// of its crate are decided by the crate analysis, which reads `crate_shadowed`.
    pub(super) fn shadow(&mut self, name: &str) {
        let named = RustPreludeMacros::named(name);
        if named != RustPreludeMacros::NONE {
            self.rows.shadowed.push(named);
        }
    }

    /// The implicit expression macros are unavailable under a changed prelude.
    pub(super) fn shadow_expressions(&mut self, root: bool) {
        self.rows.shadowed.push(RustPreludeMacros::EXPRESSIONS);
        if root {
            self.rows
                .crate_shadowed
                .push(RustPreludeMacros::EXPRESSIONS);
        }
    }

    /// Records an import that can replace any prelude macro.
    pub(super) fn shadow_all(&mut self) {
        self.rows.shadowed.push(RustPreludeMacros::ALL);
    }

    /// Records a crate-root `extern crate` item that can replace any prelude macro in
    /// every file of the crate.
    pub(super) fn shadow_crate(&mut self) {
        self.shadow_all();
        self.rows.crate_shadowed.push(RustPreludeMacros::ALL);
    }

    pub(in crate::static_analysis) fn shadowed(&self) -> RustPreludeMacros {
        union(&self.rows.shadowed)
    }

    pub(in crate::static_analysis) fn crate_shadowed(&self) -> RustPreludeMacros {
        union(&self.rows.crate_shadowed)
    }
}

fn union(sets: &[RustPreludeMacros]) -> RustPreludeMacros {
    sets.iter()
        .fold(RustPreludeMacros::NONE, |all, set| all.union(*set))
}

struct Definition {
    scope: ByteRange,
    binds_argument: bool,
}

impl Kinds {
    pub(super) fn record_macro_definition<'source>(
        &self,
        visited: Visited<'_, '_>,
        source: &'source str,
        macros: &mut Macros<'source>,
    ) -> Result<(), RiftError> {
        let definition = visited.syntax_element();
        if let Some(name) = definition
            .child_by_field_id(self.name)
            .and_then(|name| written(name, source))
            && let Some(scope) = enclosing(visited, &self.scopes)
        {
            let attributes = visited.previous_sibling().is_some_and(|previous| {
                let previous = previous.syntax_element();
                previous.kind_id() == self.attribute || previous.is_extra()
            });
            let binds_argument = !attributes && simple_binding(definition, source).is_some();
            let scope = byte_range(scope.syntax_element())?;
            let start = byte_range(definition)?.start;
            let attributes = RustPreludeMacros::named(name).attributes_only();
            if attributes != RustPreludeMacros::NONE {
                macros.rows.shadowed.push(attributes);
            }
            let definitions = macros.definitions.entry(name).or_default();
            discard_ended(definitions, start);
            let definition = Definition {
                scope,
                binds_argument,
            };
            if let Some(current) = definitions
                .last_mut()
                .filter(|current| current.scope == scope)
            {
                *current = definition;
            } else {
                definitions.push(definition);
            }
        }
        Ok(())
    }

    pub(super) fn record_macro_binding<'source>(
        &self,
        visited: Visited<'_, '_>,
        source: &'source str,
        macros: &mut Macros<'source>,
        facts: &mut StaticFactsParts,
    ) -> Result<(), RiftError> {
        let invocation = visited.syntax_element();
        let Some((argument, name)) = self.simple_macro_invocation(invocation, source) else {
            return Ok(());
        };
        let Some(parent) = visited.parent() else {
            return Ok(());
        };
        let statement = if parent.syntax_element().kind_id() == self.expression_statement {
            parent
        } else {
            visited
        };
        let Some(block) = statement
            .parent()
            .map(Visited::syntax_element)
            .filter(|block| block.kind_id() == self.scopes[1])
        else {
            return Ok(());
        };
        let Some(definitions) = macros.definitions.get_mut(name) else {
            return Ok(());
        };
        let range = byte_range(statement.syntax_element())?;
        discard_ended(definitions, range.start);
        if definitions
            .last()
            .is_some_and(|definition| definition.binds_argument)
        {
            facts.bindings.push(binding(
                argument,
                block,
                range.end,
                StaticBindingKind::Shadow,
            )?);
        }
        Ok(())
    }

    fn simple_macro_invocation<'tree, 'source>(
        &self,
        invocation: Node<'tree>,
        source: &'source str,
    ) -> Option<(Node<'tree>, &'source str)> {
        let name = invocation
            .child_by_field_id(self.macro_name)
            .filter(|name| name.kind_id() == self.identifier)?;
        let arguments = invocation.named_child(1)?;
        let argument = arguments.child(1)?;
        if arguments.child_count() == 3
            && argument.kind_id() == self.identifier
            && !invocation.has_error()
        {
            Some((argument, written(name, source)?))
        } else {
            None
        }
    }
}

/// Whether the file defines a macro outside its other items that can bind its argument. Such
/// a definition adds bindings to the functions behind it.
pub(crate) fn holds_binding_macro(root: Node<'_>, source: &str) -> bool {
    let mut cursor = root.walk();
    root.named_children(&mut cursor).any(|item| {
        item.kind_id() == K::MacroDefinition.id() && simple_binding(item, source).is_some()
    })
}

/// A single ident argument is bound by an unconditional let in the expansion.
fn simple_binding(definition: Node<'_>, source: &str) -> Option<()> {
    if definition.has_error() || definition.named_child_count() != 2 {
        return None;
    }
    let rule = definition.named_child(1)?;
    let pattern = rule.child_by_field_name("left")?;
    let expansion = rule.child_by_field_name("right")?;
    if pattern.child_count() != 3 || expansion.child_count() != 7 {
        return None;
    }
    let argument = pattern.child(1)?;
    let variable = written(argument.child_by_field_name("name")?, source)?;
    (written(argument.child_by_field_name("type")?, source)
        .is_some_and(|text| RustKeyword::Ident.matches(text))
        && written(expansion.child(1)?, source).is_some_and(|text| RustKeyword::Let.matches(text))
        && written(expansion.child(2)?, source) == Some(variable)
        && written(expansion.child(3)?, source) == Some(K::Equals.as_str())
        && expansion.child(4)?.kind_id() == crate::RustGrammarSyntaxKind::Identifier.id()
        && written(expansion.child(5)?, source) == Some(K::Semicolon.as_str()))
    .then_some(())
}

/// The syntax walk visits authored statements in order, so an ended scope stays ended.
fn discard_ended(definitions: &mut Vec<Definition>, position: u64) {
    while definitions
        .last()
        .is_some_and(|definition| !definition.scope.contains(position))
    {
        definitions.pop();
    }
}

fn written<'source>(node: Node<'_>, source: &'source str) -> Option<&'source str> {
    source.get(node.byte_range())
}
