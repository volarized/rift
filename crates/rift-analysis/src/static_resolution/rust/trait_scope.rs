//! The traits visible in the module and imports around a method call.

use super::receivers::{CallPlace, Fit, enclosing_method};
use super::value_types::IMPORTS_READ_MAX;
use super::{
    File, GlobTarget, Method, Namespace, Namespaces, Target, Work, enclosing_inherent_impl,
    same_declaration,
};
use rift_syntax::{RustKeyword, RustSymbolKind, StaticRustUse};

/// A method that a call can take, as far as its trait and its implementation are read.
#[derive(Clone, Copy)]
pub(super) struct Visible<'source> {
    pub(super) method: Method<'source>,
    pub(super) is_inherent: bool,
    /// Whether its trait is known to be in scope, and its implementation to be for the
    /// type the call is written with.
    pub(super) is_known: bool,
}

/// The method `select` takes of `candidates`. Where it takes another one of those that
/// `is_known` holds for alone, the others decide, and there is no answer.
pub(super) fn settled<'source, T>(
    candidates: &[T],
    is_known: impl Fn(&T) -> bool,
    mut select: impl FnMut(&[&T]) -> Option<Method<'source>>,
) -> Option<Method<'source>> {
    let all = candidates.iter().collect::<Vec<_>>();
    let chosen = select(&all)?;
    let known = candidates.iter().filter(|candidate| is_known(candidate));
    let known = known.collect::<Vec<_>>();
    if known.is_empty() || known.len() == all.len() {
        return Some(chosen);
    }
    select(&known).filter(|method| same_declaration(method.target, chosen.target))
}

impl<'source> Namespaces<'source> {
    /// Whether a trait is admitted and visible here, including renamed imports. `None`
    /// where an import that is not read to its end can give it.
    pub(super) fn trait_in_scope(
        &self,
        file: &File<'source>,
        position: u64,
        declared: Target<'source>,
        work: &mut Work,
    ) -> Option<bool> {
        if !self.available(declared) {
            return Some(false);
        }
        let module = self.module(file, position, work)?;
        let scope = self.module_scope(file, position, work)?;
        let inner = work.rust_owners.import_scope(file, scope, position);
        if let Some(known) = work.rust_owners.trait_scope(file, scope, inner, declared) {
            return known;
        }
        let name = declared.symbol.name.as_str();
        let imports = file
            .facts
            .rust_uses()
            .iter()
            .filter(|import| {
                import.scope.contains(position)
                    && self.module(file, import.range.start, &mut Work::new()) == Some(module)
            })
            .collect::<Vec<_>>();
        // A file that several crates compile has a module in each, and `file` is read in one.
        let is_beside = if declared.file.path == file.document.path {
            self.module(file, declared.symbol.item_range.start, work) == Some(module)
        } else {
            self.module_of(declared, work) == Some(module)
        };
        let answer = if is_beside {
            // A trait declared in a body has no path of its module.
            self.resolved_path(file, position, &[name], work)
                .and_then(|path| self.lookup(file, position, &path, Namespace::Type, work))
                .map(|target| same_declaration(target, declared))
        } else if imports.len() > IMPORTS_READ_MAX {
            work.rust_owners.end_walk(file, "imports");
            None
        } else {
            let mut is_unknown = false;
            let mut is_found = imports.iter().any(|import| import.glob)
                && self
                    .glob_target(file, position, name, Namespace::Type, None, work)
                    .and_then(GlobTarget::target)
                    .is_some_and(|target| same_declaration(target, declared));
            for import in imports {
                if is_found {
                    break;
                }
                work.charge();
                let mut is_open = false;
                let mut gives = |import: &StaticRustUse, work: &mut Work| {
                    let path = if file.conditional(import.range) {
                        file.use_parts(import.range, work)
                    } else {
                        self.import_path(file, import.range, work)
                    };
                    let Some(path) = path else {
                        is_open = true;
                        return false;
                    };
                    let given = self.lookup(file, import.range.start, &path, Namespace::Type, work);
                    // An import under a condition, and one that ends nowhere, can still be
                    // the one of the trait.
                    let is_read = given.is_some() && !file.conditional(import.range);
                    let is_named = import.glob || path.last().is_some_and(|last| last == name);
                    is_open |= !is_read && is_named;
                    is_read && given.is_some_and(|given| same_declaration(given, declared))
                };
                if import.glob && !file.conditional(import.range) {
                    // What a module imports for itself is not told from what it gives.
                    is_unknown |= self.glob_can_give(file, import, &mut gives, work);
                } else {
                    is_found = gives(import, work);
                }
                is_unknown |= is_open;
            }
            match (is_found, is_unknown) {
                (true, _) => Some(true),
                (false, true) => None,
                (false, false) => Some(false),
            }
        };
        work.rust_owners
            .keep_trait_scope(file, scope, inner, declared, answer);
        answer
    }

    /// Whether the implementation around `position` is one of the trait `declared`, which is
    /// in scope there without an import.
    fn is_implemented_around(
        &self,
        file: &File<'source>,
        position: u64,
        declared: Target<'source>,
        work: &mut Work,
    ) -> bool {
        enclosing_inherent_impl(file, position).is_some_and(|around| {
            file.heritage_from(around.type_path).any(|edge| {
                self.edge_type_target(file, edge.target, work)
                    .is_some_and(|implemented| same_declaration(implemented, declared))
            })
        })
    }

    /// The `methods` that a call at the given place can take. One is left out where its
    /// trait is not in scope, where it is private to another module, or where another one
    /// has an implementation for the type the call is written with and it has not.
    pub(super) fn visible_methods(
        &self,
        at: CallPlace<'_, 'source>,
        methods: Vec<Method<'source>>,
        work: &mut Work,
    ) -> Option<Vec<Visible<'source>>> {
        let (file, position, _) = at;
        let mut visible = Vec::new();
        let mut unfit = Vec::new();
        let mut has_fit = false;
        for method in methods {
            work.charge();
            let declared = self.source_files.naming(method.target)?;
            let mut is_known = self.available(method.target);
            let mut is_inherent = true;
            let mut is_in_scope = true;
            for edge in self.implemented_traits(&method)? {
                is_inherent = false;
                // The scope of a trait that no selected source declares is not read.
                let implemented = self
                    .edge_type_target(declared, edge.target, work)
                    .filter(|target| RustSymbolKind::Trait.matches(target.symbol.kind));
                let scope = implemented.and_then(|implemented| {
                    if self.is_implemented_around(file, position, implemented, work) {
                        return Some(true);
                    }
                    self.trait_in_scope(file, position, implemented, work)
                });
                is_known &= scope.is_some();
                is_in_scope &= scope != Some(false);
            }
            let is_private = is_inherent
                && method.target.symbol.visibility.is_some()
                && !self.declaration_visible(file, position, method.target, work);
            if !is_in_scope || is_private {
                continue;
            }
            let fit = self.method_arguments_fit(at, method, work);
            let is_unfit = fit.is_some_and(Fit::is_none);
            has_fit |= fit.is_some() && !is_unfit;
            let kept = if is_unfit { &mut unfit } else { &mut visible };
            kept.push(Visible {
                method,
                is_inherent,
                is_known: is_known && fit.is_some() && !is_unfit,
            });
        }
        // One type can be written in two ways, so different arguments alone refuse no method.
        if !has_fit {
            visible.extend(unfit);
        }
        Some(visible)
    }

    /// The declaration of the one of `methods` that a call at the given place takes.
    pub(super) fn visible_method(
        &self,
        at: CallPlace<'_, 'source>,
        methods: Vec<Method<'source>>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let candidates = self.visible_methods(at, methods, work)?;
        let is_known = |candidate: &Visible<'source>| candidate.is_known;
        let method = settled(&candidates, is_known, |candidates| {
            let candidates = candidates.iter().map(|candidate| **candidate);
            self.selected_method(at, &candidates.collect::<Vec<_>>(), work)
        })?;
        self.reached(at.0, at.1, method, work)
    }

    /// The method of `candidates` for one type. An inherent one comes first, and the
    /// arguments of the type choose among several of them.
    pub(super) fn selected_method(
        &self,
        at: CallPlace<'_, 'source>,
        candidates: &[Visible<'source>],
        work: &mut Work,
    ) -> Option<Method<'source>> {
        let of_kind = |is_inherent: bool| {
            let methods = candidates.iter();
            let methods = methods.filter(|candidate| candidate.is_inherent == is_inherent);
            methods
                .map(|candidate| candidate.method)
                .collect::<Vec<_>>()
        };
        match (of_kind(true).as_slice(), of_kind(false).as_slice()) {
            ([method], _) | ([], [method]) => Some(*method),
            ([], methods) => enclosing_method(at.0, at.1, methods),
            (methods, _) => self.method_for_arguments(at, methods, work),
        }
    }

    /// The declaration of `method`, where the configuration admits it and a call at
    /// `position` can see it.
    pub(super) fn reached(
        &self,
        file: &File<'source>,
        position: u64,
        method: Method<'source>,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let target = method.target;
        let visibility = target.symbol.visibility.as_deref();
        let is_visible = visibility.is_none_or(|written| RustKeyword::Pub.matches(written))
            || self.declaration_visible(file, position, target, work);
        (is_visible && self.available(target)).then_some(target)
    }
}
