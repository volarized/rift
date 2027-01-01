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
    pub(super) scope_only: bool,
}

/// Leaves out the defaults that are not known to apply, where an implementation writes a
/// method of the name. An unknown build still participates in probing. `read` gives
/// whether a method of the package is known to apply, and the method.
pub(super) fn leave_out_open_defaults<'source, T>(
    candidates: &mut Vec<T>,
    read: impl Fn(&T) -> Option<(bool, Method<'source>)>,
) {
    let is_written =
        |candidate: &T| read(candidate).is_some_and(|(_, method)| !method.is_default());
    if candidates.iter().any(is_written) {
        candidates.retain(|candidate| {
            read(candidate).is_none_or(|(is_known, method)| {
                is_known || method.conditional || !method.is_default()
            })
        });
    }
}

/// The method `select` takes of `candidates`. Where it takes another one of those that are
/// known to apply alone, the others decide, and there is no answer. A default does not
/// decide so against a method that an implementation writes.
pub(super) fn settled<'source, T>(
    candidates: &[T],
    visible: impl Fn(&T) -> &Visible<'source>,
    mut select: impl FnMut(&[&T]) -> Option<Method<'source>>,
) -> Option<Method<'source>> {
    let all = candidates.iter().collect::<Vec<_>>();
    let chosen = select(&all)?;
    let known = candidates
        .iter()
        .filter(|candidate| visible(candidate).is_known)
        .collect::<Vec<_>>();
    let is_open = known
        .iter()
        .any(|candidate| chosen.is_default() || !visible(candidate).method.is_default());
    if !is_open || known.len() == all.len() {
        return Some(chosen);
    }
    select(&known).filter(|method| same_declaration(method.target, chosen.target))
}

/// Implementations that use the same trait body name one source declaration.
pub(super) fn distinct_defaults<'source>(
    methods: impl IntoIterator<Item = Method<'source>>,
) -> Vec<Method<'source>> {
    let mut selected = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for method in methods {
        let target = method.target;
        if !method.is_default() || seen.insert((target.file.path, target.symbol.item_range)) {
            selected.push(method);
        }
    }
    selected
}

/// An unknown scope cannot displace one known trait at the same receiver form.
pub(super) fn known_trait_method<'source>(
    candidates: &[Visible<'source>],
) -> Option<Method<'source>> {
    let mut known = candidates
        .iter()
        .filter(|candidate| candidate.is_known && !candidate.is_inherent);
    let chosen = known.next()?;
    if known.next().is_some() {
        return None;
    }
    let form = super::self_kind(chosen.method.target)?;
    if matches!(form, super::SelfKind::Other | super::SelfKind::Absent) {
        return None;
    }
    candidates
        .iter()
        .filter(|candidate| !candidate.is_known)
        .all(|candidate| {
            candidate.scope_only
                && !candidate.is_inherent
                && super::self_kind(candidate.method.target) == Some(form)
        })
        .then_some(chosen.method)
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
        let declaring = self.source_files.naming(declared)?;
        let admitted_here = self.admitted_here(file, position, declared);
        if declaring.inactive(declared.symbol.item_range) && !admitted_here {
            return Some(false);
        }
        let is_admitted = admitted_here || self.available(declared);
        let module = self.module(file, position, work)?;
        let scope = self.module_scope(file, position, work)?;
        let inner = work.rust_owners.import_scope(file, scope, position);
        let test = module
            .first()
            .is_some_and(|key| super::test_build::is_test(key));
        if test
            && self.reader_path(file, position, declared)?.first() == module.first()
            && !self.in_test_build(declared)
        {
            return Some(false);
        }
        if let Some(known) = work
            .rust_owners
            .trait_scope(file, scope, inner, declared, test)
        {
            return known;
        }
        let name = declared.symbol.name.as_str();
        let imports = file
            .facts
            .rust_uses()
            .iter()
            .filter(|import| {
                import.scope.contains(position)
                    && file.visible_from(import.range, position)
                    && self
                        .module(file, import.range.start, &mut Work::new())
                        .is_some_and(|path| super::test_build::same_module(path, module))
            })
            .collect::<Vec<_>>();
        // A file that several crates compile has a module in each, and `file` is read in one.
        let is_beside = if declared.file.path == file.document.path {
            self.module(file, declared.symbol.item_range.start, work)
                .is_some_and(|path| super::test_build::same_module(path, module))
        } else {
            self.module_of(declared, work)
                .is_some_and(|path| super::test_build::same_module(path, module))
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
                let mut gives = |file: &File<'source>, import: &StaticRustUse, work: &mut Work| {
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
                    is_unknown |=
                        self.glob_can_give(file, position, import, name, &mut gives, work);
                } else {
                    is_found = gives(file, import, work);
                }
                is_unknown |= is_open;
            }
            match (is_found, is_unknown) {
                (true, _) => Some(true),
                (false, true) => None,
                (false, false) => Some(false),
            }
        };
        // A trait the configuration leaves open is never certain to be in scope.
        let answer = answer.filter(|is_in_scope| is_admitted || !is_in_scope);
        work.rust_owners
            .keep_trait_scope(file, scope, inner, declared, test, answer);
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
        // Refuse the whole choice before probing an incomplete candidate set.
        if methods.len() > super::METHODS_MAX {
            work.rust_owners.end_walk(file, "methods");
            return None;
        }
        let mut visible = Vec::new();
        let mut unfit = Vec::new();
        let mut has_fit = false;
        for method in methods {
            work.charge();
            let declared = self.method_file(method)?;
            let mut is_known = self.method_available(file, position, method);
            let mut scope_only = false;
            let otherwise_known = is_known;
            let implemented = if let Some(trait_) = method.provided {
                vec![Some(trait_)]
            } else {
                self.implemented_traits(&method)?
                    .map(|edge| {
                        self.edge_type_target(declared, edge.target, work)
                            .filter(|target| RustSymbolKind::Trait.matches(target.symbol.kind))
                    })
                    .collect()
            };
            let is_inherent = implemented.is_empty();
            let mut is_in_scope = true;
            let mut identities_known = true;
            for implemented in implemented {
                identities_known &= implemented.is_some();
                let scope = implemented.and_then(|implemented| {
                    if self.is_implemented_around(file, position, implemented, work) {
                        return Some(true);
                    }
                    self.trait_in_scope(file, position, implemented, work)
                });
                scope_only |= scope.is_none();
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
                scope_only: scope_only
                    && otherwise_known
                    && identities_known
                    && fit.is_some()
                    && !is_unfit,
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
        let mut candidates = self.visible_methods(at, methods, work)?;
        leave_out_open_defaults(&mut candidates, |candidate| {
            Some((candidate.is_known, candidate.method))
        });
        let method = settled(
            &candidates,
            |candidate| candidate,
            |candidates| {
                let candidates = candidates.iter().map(|candidate| **candidate);
                self.selected_method(at, &candidates.collect::<Vec<_>>(), work)
            },
        )?;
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
            let methods = candidates
                .iter()
                .filter(|candidate| candidate.is_known)
                .chain(candidates.iter().filter(|candidate| !candidate.is_known));
            let methods = methods.filter(|candidate| candidate.is_inherent == is_inherent);
            distinct_defaults(methods.map(|candidate| candidate.method))
        };
        match (of_kind(true).as_slice(), of_kind(false).as_slice()) {
            ([method], _) | ([], [method]) => Some(*method),
            ([], methods) => enclosing_method(at.0, at.1, methods)
                .or_else(|| known_trait_method(candidates))
                .or_else(|| self.generic_default(at, candidates, work)),
            (methods, _) => self.method_for_arguments(at, methods, work),
        }
    }

    fn admitted_here(&self, file: &File<'source>, position: u64, target: Target<'source>) -> bool {
        file.guard(position).is_some_and(|source| {
            self.source_files
                .naming(target)
                .and_then(|owner| owner.guard(target.symbol.item_range.start))
                .is_some_and(|required| source.permits(required))
        })
    }

    fn method_available(
        &self,
        file: &File<'source>,
        position: u64,
        method: Method<'source>,
    ) -> bool {
        !method.conditional
            && (self.available(method.target) || self.admitted_here(file, position, method.target))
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
        (is_visible && self.method_available(file, position, method)).then_some(target)
    }
}
