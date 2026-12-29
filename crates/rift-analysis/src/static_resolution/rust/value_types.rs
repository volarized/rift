//! The type `?` takes out of a value.
//!
//! `value?` has the type the standard library gives the value inside `Result` or `Option`: the
//! first type argument, written with the function that returns the value or with the local that
//! holds it. A type alias of the package is followed to the type it stands for. A type behind
//! an alias of another package is not known.

use rift_syntax::{ByteRange, RustStdName, RustSymbolKind, StaticBindingKind, StaticRustUse};
use std::collections::BTreeSet;

use super::receivers::{
    UndeclaredType, argument_ranges, arguments_after, split_references, subrange,
};
use super::reference_owners::VALUES_FOLLOWED_MAX;
use super::references::ReceiverOwner;
use super::{
    Around, Namespaces, inner_value, is_type_binding, is_value_binding, path_segments,
    structural_owner,
};
use crate::static_resolution::external::RUST_RUNTIME_CRATES;
use crate::static_resolution::{Binding, File, Target, Work};

/// Most aliases the type of a tried value stands behind.
const ALIASES_MAX: usize = 32;

/// Most imports of a file that a `?` reads to know that none gives the name `Result` or
/// `Option`. Every `?` of the file reads them again.
pub(super) const IMPORTS_READ_MAX: usize = 1 << 10;

/// The standard types whose first type argument is what `?` gives.
const TRIED: [RustStdName; 3] = [
    RustStdName::Result,
    RustStdName::IoResult,
    RustStdName::Option,
];

/// A type where it is written.
pub(super) type Written<'index, 'source> = (&'index File<'source>, ByteRange);

/// A use of a type alias and the parameters the alias declares.
struct AliasUse<'index, 'source> {
    used: &'index File<'source>,
    arguments: Vec<ByteRange>,
    declared: &'index File<'source>,
    parameters: Vec<ByteRange>,
}

impl<'source> Namespaces<'source> {
    /// The owner of `tried?`.
    pub(super) fn tried_owner(
        &self,
        file: &File<'source>,
        tried: ByteRange,
        work: &mut Work,
    ) -> Option<ReceiverOwner<'source>> {
        let ((file, written), count) = self.written_type(file, tried, work)?;
        let mut taken = (file, written);
        for _ in 0..count {
            taken = self.taken_type(taken, work)?;
        }
        let (file, range) = taken;
        let (_, named) = split_references(file.text(range)?);
        let named = subrange(file, range, named)?;
        let (owner, ended) = self.edge_type_target_in_crate(file, named, work)?;
        (!structural_owner(owner)).then_some(ReceiverOwner::Target(owner, ended))
    }

    /// The type written for the value behind every `?` of `tried?`, and their number.
    fn written_type<'index>(
        &'index self,
        file: &'index File<'source>,
        mut value: ByteRange,
        work: &mut Work,
    ) -> Option<(Written<'index, 'source>, usize)> {
        let mut tries = 1;
        for _ in 0..VALUES_FOLLOWED_MAX {
            work.charge();
            let call = self.initializer(file, value);
            if !matches!(call, rift_syntax::StaticCallMatch::Missing) {
                let (callable, declared) = self.call_in_crate(file, call.unique()?, work)?;
                if !self.is_read_in_own_crate(declared, callable) {
                    return None;
                }
                return Some((self.declared_type(callable)?, tries));
            }
            if let Some((around, inner)) = inner_value(file, value) {
                match around {
                    Around::Reference(_) => return None,
                    Around::Parentheses => {}
                    Around::Try => tries += 1,
                }
                value = inner;
                continue;
            }
            let name = file.text(value)?;
            let Binding::Found(binding) = file.binding(name, value.start, is_value_binding, work)
            else {
                return None;
            };
            match binding.kind {
                StaticBindingKind::RustReceiver { type_path } => {
                    return Some(((file, type_path), tries));
                }
                StaticBindingKind::RustValue { initializer } => value = initializer,
                _ => return None,
            }
        }
        work.rust_owners.end_walk(file, "values");
        None
    }

    /// The type a callable returns or an alias stands for, where it is written.
    pub(super) fn declared_type(&self, target: Target<'source>) -> Option<Written<'_, 'source>> {
        let file = self.source_files.naming(target)?;
        let name = target.symbol.name_range?;
        let written = file.declared_types.get(&name).copied().flatten()?;
        Some((file, written))
    }

    /// What `?` takes out of a value of the type `written`.
    fn taken_type<'index>(
        &'index self,
        mut written: Written<'index, 'source>,
        work: &mut Work,
    ) -> Option<Written<'index, 'source>> {
        let mut aliases = Vec::new();
        for _ in 0..ALIASES_MAX {
            work.charge();
            let (file, range) = written;
            let arguments = arguments_after(file, range, work)
                .and_then(|arguments| argument_ranges(file, arguments))
                .unwrap_or_default();
            let Some((alias, declared)) = self.edge_type_target_in_crate(file, range, work) else {
                let first = *arguments.first()?;
                return self
                    .is_tried(file, range, work)
                    .then(|| behind_aliases((file, first), &aliases))
                    .flatten();
            };
            if !RustSymbolKind::TypeAlias.matches(alias.symbol.kind)
                || !self.is_read_in_own_crate(declared, alias)
            {
                return None;
            }
            written = self.declared_type(alias)?;
            let parameters = arguments_after(written.0, alias.symbol.name_range?, work)
                .and_then(|parameters| argument_ranges(written.0, parameters))
                .unwrap_or_default();
            aliases.push(AliasUse {
                used: file,
                arguments,
                declared: written.0,
                parameters,
            });
        }
        None
    }

    /// Whether the type at `range`, which no selected source declares, is one of [`TRIED`].
    fn is_tried(&self, file: &File<'source>, range: ByteRange, work: &mut Work) -> bool {
        let Some(UndeclaredType::Path(path)) = self.undeclared_type(file, range, work) else {
            return false;
        };
        is_tried_path(&path) && self.keeps_prelude_name(file, range, work)
    }

    /// Whether no glob import gives the name at `range` in front of the standard prelude.
    fn keeps_prelude_name(&self, file: &File<'source>, range: ByteRange, work: &mut Work) -> bool {
        let position = range.start;
        let Some(parts) = file
            .text(range)
            .and_then(|written| path_segments(written, work))
        else {
            return false;
        };
        let [name] = parts.as_slice() else {
            return true;
        };
        // An item under a condition also has the name, but no row of the module.
        if file.named(name).len() != 0 {
            return false;
        }
        let imported = file.binding(name, position, is_type_binding, work);
        if matches!(imported, Binding::Found(_)) {
            return true;
        }
        let module = self.module(file, position, work);
        let imports = file
            .facts
            .rust_uses()
            .iter()
            .filter(|import| {
                import.scope.contains(position)
                    && !file.conditional(import.range)
                    && self.module(file, import.range.start, &mut Work::new()) == module
            })
            .collect::<Vec<_>>();
        if imports.len() > IMPORTS_READ_MAX {
            work.rust_owners.end_walk(file, "imports");
            return false;
        }
        let mut imports = imports.iter();
        if !imports.any(|import| import.glob && import.scope.contains(position)) {
            return true;
        }
        matches!(
            self.glob_type(file, position, name, work),
            Some(UndeclaredType::Path(path)) if is_tried_path(&path)
        )
    }
}

fn is_tried_path(path: &[String]) -> bool {
    let Some((root, below)) = path.split_first() else {
        return false;
    };
    let below = below.join("::");
    RustStdName::Std.matches(root) && TRIED.iter().any(|name| name.matches(&below))
}

/// The type `written` behind the innermost of `aliases`, with the argument in its place where
/// it is a parameter of the alias.
fn behind_aliases<'index, 'source>(
    mut written: Written<'index, 'source>,
    aliases: &[AliasUse<'index, 'source>],
) -> Option<Written<'index, 'source>> {
    for alias in aliases.iter().rev() {
        let name = written.0.text(written.1)?;
        let mut parameters = alias.parameters.iter().enumerate();
        let Some((position, &parameter)) = parameters.find(|(_, parameter)| {
            alias
                .declared
                .text(**parameter)
                .is_some_and(|text| parameter_name(text) == name)
        }) else {
            // The type names nothing the aliases further out give.
            return Some(written);
        };
        let Some(&argument) = alias.arguments.get(position) else {
            let (_, default) = alias.declared.text(parameter)?.split_once('=')?;
            let default = subrange(alias.declared, parameter, default.trim())?;
            return Some((alias.declared, default));
        };
        written = (alias.used, argument);
    }
    Some(written)
}

/// The name of a written type parameter, without its bounds and default.
fn parameter_name(written: &str) -> &str {
    written.split([':', '=']).next().unwrap_or(written).trim()
}

impl<'source> Namespaces<'source> {
    /// Whether the glob `import` can give what `gives` tells of an import. It is asked for
    /// each import of a module of `file`, as the one around `mod tests { use super::*; }`,
    /// and for a glob of the standard library. The items the module declares are left to the
    /// caller. Any other module can give anything.
    pub(super) fn glob_can_give(
        &self,
        file: &File<'source>,
        import: &StaticRustUse,
        gives: &mut dyn FnMut(&StaticRustUse, &mut Work) -> bool,
        work: &mut Work,
    ) -> bool {
        let mut read = BTreeSet::new();
        let mut open = vec![import];
        while let Some(import) = open.pop() {
            if is_of_runtime(file, import) {
                if gives(import, work) {
                    return true;
                }
                continue;
            }
            let module = self.import_path(file, import.range, work);
            let Some(module) = module.filter(|module| self.has_module(file, module)) else {
                return true;
            };
            if read.contains(&module) {
                continue;
            }
            if read.len() >= MODULES_READ_MAX {
                work.rust_owners.end_walk(file, "glob imports");
                return true;
            }
            for import in file.facts.rust_uses() {
                work.charge();
                if self.module(file, import.range.start, work) != Some(module.as_slice()) {
                    continue;
                }
                if import.glob {
                    open.push(import);
                } else if gives(import, work) {
                    return true;
                }
            }
            read.insert(module);
        }
        false
    }

    /// Whether the items of `module` are written in `file`.
    fn has_module(&self, file: &File<'source>, module: &[String]) -> bool {
        self.file_module_paths(file).is_some_and(|modules| {
            let mut inline = modules.inline.iter();
            modules.base == module || inline.any(|inline| inline.path == module)
        })
    }
}

const MODULES_READ_MAX: usize = 8;
fn is_of_runtime(file: &File<'_>, import: &StaticRustUse) -> bool {
    let first = import.path.first().and_then(|first| file.text(*first));
    let root = first.and_then(|first| first.split("::").next());
    root.is_some_and(|root| RUST_RUNTIME_CRATES.contains(&root.trim()))
}
