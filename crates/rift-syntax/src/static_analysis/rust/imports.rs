//! Rust imports retain each leaf and its enclosing path components.

use crate::provider::RowBudget;
use rift_error::RiftError;
use tree_sitter::Node;

use super::{Kinds, Macros};
use crate::extract::{Visited, byte_range};
use crate::static_analysis::{
    RustPreludeMacros, StaticBindingKind, StaticFactsParts, StaticRustUse, binding, enclosing,
};
use crate::{RustGrammarSyntaxKind as K, RustStdName};

impl Kinds {
    pub(super) fn record_extern_crate(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
        macros: &mut Macros<'_>,
    ) -> Result<(), RiftError> {
        let declaration = visited.syntax_element();
        let Some(scope) = enclosing(visited, &self.scopes)
            .map(Visited::syntax_element)
            .or_else(|| super::recovered_file(visited))
        else {
            return Ok(());
        };
        let Some(crate_name) = declaration.child_by_field_id(self.name) else {
            return Ok(());
        };
        let name = declaration
            .child_by_field_id(self.alias)
            .unwrap_or(crate_name);
        if declaration.has_error() || crate_name.is_missing() || name.is_missing() {
            return Ok(());
        }
        if self.standard_root(name, source) && !self.standard_root(crate_name, source) {
            if scope.parent().is_none() {
                macros.shadow_crate();
            } else {
                macros.shadow_all();
            }
        }
        facts.bindings.push(binding(
            name,
            scope,
            byte_range(scope)?.start,
            StaticBindingKind::RustExternCrate {
                crate_name: byte_range(crate_name)?,
            },
        )?);
        Ok(())
    }

    pub(super) fn record_import(
        &self,
        visited: Visited<'_, '_>,
        source: &str,
        facts: &mut StaticFactsParts,
        budget: &mut RowBudget,
        macros: &mut Macros<'_>,
    ) -> Result<(), RiftError> {
        let element = visited.syntax_element();
        let Some(scope) = enclosing(visited, &self.scopes)
            .map(Visited::syntax_element)
            .or_else(|| super::recovered_file(visited))
        else {
            return Ok(());
        };
        let Some(argument) = element.child_by_field_id(self.argument) else {
            return Ok(());
        };
        let mut declaration_cursor = element.walk();
        let visibility = element
            .named_children(&mut declaration_cursor)
            .find(|child| child.kind_id() == self.visibility_modifier)
            .map(byte_range)
            .transpose()?;
        // Resolve the first group root once, shared by every leaf below it.
        let mut prefix = Vec::new();
        let mut pending = vec![(argument, 0, None)];
        let mut cursor = element.walk();
        while let Some((element, length, root)) = pending.pop() {
            prefix.truncate(length);
            if element.kind_id() == self.use_list[0] {
                for child in element
                    .named_children(&mut cursor)
                    .filter(|child| !child.is_extra())
                {
                    charge(budget, 1)?;
                    pending.push((child, prefix.len(), root));
                }
            } else if element.kind_id() == self.use_list[1] {
                let path = element.child_by_field_id(self.path);
                if let Some(path) = path {
                    charge(budget, 1)?;
                    prefix.push(byte_range(path)?);
                }
                if let Some(list) = element
                    .named_children(&mut cursor)
                    .find(|child| child.kind_id() == self.use_list[0])
                {
                    let root = root.or_else(|| path.and_then(|path| self.import_root(path)));
                    pending.push((list, prefix.len(), root));
                }
            } else {
                let leaf = Leaf {
                    element,
                    scope,
                    root,
                    visibility,
                };
                charge(budget, prefix.len())?;
                self.import_leaf(leaf, prefix.clone(), source, facts, budget, macros)?;
            }
        }
        Ok(())
    }

    fn import_leaf(
        &self,
        Leaf {
            element,
            scope,
            root,
            visibility,
        }: Leaf<'_>,
        mut prefix: Vec<crate::ByteRange>,
        source: &str,
        facts: &mut StaticFactsParts,
        budget: &mut RowBudget,
        macros: &mut Macros<'_>,
    ) -> Result<(), RiftError> {
        let glob = element.kind_id() == self.use_list[2];
        let (path, name) = if element.kind_id() == self.use_alias {
            (
                element.child_by_field_id(self.path),
                element.child_by_field_id(self.alias),
            )
        } else if glob {
            (element.named_child(0), Some(element))
        } else {
            (
                Some(element),
                element.child_by_field_id(self.name).or(Some(element)),
            )
        };
        if glob {
            let from = root.or(path).and_then(|path| self.import_root(path));
            match from {
                Some(root) if self.standard_root(root, source) => {}
                Some(root)
                    if !matches!(
                        K::from_id(root.kind_id()),
                        Some(K::Crate | K::SelfValue | K::Super)
                    ) =>
                {
                    macros.shadow_all();
                }
                _ => macros.shadow_expressions(false),
            }
        }
        if glob && path.is_none() && !prefix.is_empty() {
            facts.rust_uses.push(StaticRustUse {
                range: byte_range(element)?,
                path: prefix,
                scope: self.static_scope(scope)?,
                glob: true,
                shadow: RustPreludeMacros::NONE,
                visibility,
            });
            return Ok(());
        }
        let Some((path, mut name)) = path
            .zip(name)
            .filter(|(path, name)| !path.is_missing() && !name.is_missing())
        else {
            return Ok(());
        };
        if name.kind_id() == self.self_value
            && let Some(group) = element.parent().and_then(|parent| parent.parent())
            && let Some(group_path) = group.child_by_field_id(self.path)
        {
            name = group_path
                .child_by_field_id(self.name)
                .unwrap_or(group_path);
        }
        let range = byte_range(path)?;
        charge(budget, 1)?;
        prefix.push(range);
        let mut shadow = RustPreludeMacros::NONE;
        if !glob {
            // A prelude macro name imported from outside the standard crates replaces it.
            if let Some(written) = source.get(name.byte_range())
                && RustPreludeMacros::named(written) != RustPreludeMacros::NONE
                && (!self.standard_root(root.unwrap_or(path), source)
                    || (element.kind_id() == self.use_alias
                        && RustPreludeMacros::named(written)
                            .intersects(RustPreludeMacros::EXPRESSIONS)
                        && source.get(
                            path.child_by_field_id(self.name)
                                .unwrap_or(path)
                                .byte_range(),
                        ) != Some(written)))
            {
                let named = RustPreludeMacros::named(written);
                if named.intersects(RustPreludeMacros::EXPRESSIONS) {
                    shadow = named;
                } else {
                    macros.shadow(written);
                }
            }
            facts.bindings.push(binding(
                name,
                scope,
                byte_range(scope)?.start,
                StaticBindingKind::RustUse { path: range },
            )?);
        }
        facts.rust_uses.push(StaticRustUse {
            range,
            path: prefix,
            scope: self.static_scope(scope)?,
            glob,
            shadow,
            visibility,
        });
        Ok(())
    }
}

/// One import leaf with the use declaration context it needs.
struct Leaf<'tree> {
    element: Node<'tree>,
    scope: Node<'tree>,
    /// First component of the outermost group path, if any.
    root: Option<Node<'tree>>,
    visibility: Option<crate::ByteRange>,
}

impl Kinds {
    /// The first component of a use path, including a leading `::`.
    fn import_root<'tree>(&self, mut path: Node<'tree>) -> Option<Node<'tree>> {
        while path.kind_id() == self.scoped_identifier {
            path = path
                .child_by_field_id(self.path)
                .or_else(|| path.child_by_field_id(self.name))?;
        }
        Some(path)
    }

    /// Whether the path starts at `std`, `core` or `alloc`.
    pub(super) fn standard_root(&self, path: Node<'_>, source: &str) -> bool {
        self.import_root(path).is_some_and(|root| {
            root.kind_id() == self.identifier
                && source.get(root.byte_range()).is_some_and(|text| {
                    RustStdName::parse(text).is_some_and(|name| {
                        matches!(
                            name,
                            RustStdName::Std | RustStdName::Core | RustStdName::Alloc
                        )
                    })
                })
        })
    }
}

#[cfg(test)]
std::thread_local! {
    pub(in crate::static_analysis) static IMPORT_STEPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn charge(budget: &mut RowBudget, count: usize) -> Result<(), RiftError> {
    #[cfg(test)]
    IMPORT_STEPS.set(IMPORT_STEPS.get() + count);
    for _ in 0..count {
        budget.consume()?;
    }
    Ok(())
}
