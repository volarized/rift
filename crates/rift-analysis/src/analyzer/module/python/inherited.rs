//! Members a public Python class inherits from a private class another module defines.
//!
//! Python privacy is a naming convention on the accessed name (PEP 8,
//! `_single_leading_underscore`); pyright's `isPrivateOrProtectedName` judges the accessed
//! name, never the class that defines it. Attribute lookup follows the MRO, so
//! `Client().run` reaches `_impl._Base.run` through the public name `run` when `Client`
//! extends `_Base`. Each module resolves its own bases (`PythonExports`); this pass follows
//! a base through the module's imports to the module that defines it, as the import system
//! binds the name, and publishes the members of the private classes it reaches there. Each
//! member keeps its defining class as owner.

use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::index::python_identifier_is_valid;
use rift_syntax::{StaticBindingKind, SyntaxFacts, SyntaxSymbol};

use super::super::{PreparedModule, SelectedFile};
use super::exports::{is_package_file, python_import_target};
use crate::analyzer::{PythonExports, is_python_identifier, python_class_bases, python_classes};

/// What a module-level name binds after its import is followed.
enum Bound<'source> {
    Module(Vec<String>),
    Class(&'source str, &'source SyntaxSymbol),
}

/// What one module-level import statement binds a local name to.
enum Import {
    /// `import a.b`, `import a.b as c`: the module itself.
    Module(Vec<String>),
    /// `from a import b`: the name `b` of module `a`, or its submodule `a.b`.
    Name(Vec<String>, String),
}

struct Module<'source> {
    path: &'source str,
    source: &'source str,
    facts: &'source SyntaxFacts,
    classes: BTreeMap<(Option<&'source str>, &'source str), &'source SyntaxSymbol>,
    /// Each module-level import with the position where it binds its name; a later import
    /// of a name replaces an earlier one.
    imports: BTreeMap<&'source str, (u64, Import)>,
}

impl<'source> Module<'source> {
    fn new(file: &SelectedFile<'source>, module: &[String]) -> Self {
        let source = file.source;
        let is_package = is_package_file(file.path.as_str());
        let spelled = |range: rift_syntax::ByteRange| {
            source.get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
        };
        let mut imports = BTreeMap::new();
        for binding in file
            .syntax
            .static_facts()
            .into_iter()
            .flat_map(rift_syntax::StaticFacts::bindings)
            // Only the module namespace holds the names a class header at module level reads.
            .filter(|binding| {
                binding.scope.start == 0
                    && usize::try_from(binding.scope.end)
                        .is_ok_and(|end| end >= source.trim_end().len())
            })
        {
            let Some(name) = spelled(binding.name) else {
                continue;
            };
            let import = match binding.kind {
                StaticBindingKind::PythonImport {
                    module: written,
                    export,
                } => {
                    let Some(target) = spelled(written)
                        .and_then(|written| python_import_target(module, is_package, written))
                    else {
                        continue;
                    };
                    match export.and_then(spelled) {
                        Some(export) => Import::Name(target, export.to_owned()),
                        None => Import::Module(target),
                    }
                }
                // `import a.b` binds its first component.
                StaticBindingKind::PythonModule { module: written } => {
                    let Some(first) =
                        spelled(written).and_then(|written| written.split('.').next())
                    else {
                        continue;
                    };
                    Import::Module(vec![first.to_owned()])
                }
                _ => continue,
            };
            imports.insert(name, (binding.available_from, import));
        }
        Self {
            path: file.path.as_str(),
            source,
            facts: file.syntax,
            classes: python_classes(file.syntax),
            imports,
        }
    }
}

struct Package<'source> {
    modules: BTreeMap<Vec<String>, Module<'source>>,
    /// The package's import count: each lookup step follows one import, so a chain ends
    /// within it, cycles included.
    steps: usize,
}

impl<'source> Package<'source> {
    /// What `name` binds in `module`, following each import to the module that defines it.
    /// The module namespace holds the binding that ran last, so of a class definition and
    /// an import of the same name the later one answers, as pyright takes the last
    /// declaration. A submodule answers a name the module neither defines nor imports, as
    /// `from package import name` falls back to `package.name`.
    fn lookup(&self, module: &[String], name: &str) -> Option<Bound<'source>> {
        let mut target = (module.to_vec(), name.to_owned());
        for _ in 0..=self.steps {
            let (module, name) = &target;
            let submodule = || {
                let mut path = module.clone();
                path.push(name.clone());
                self.modules
                    .contains_key(&path)
                    .then_some(Bound::Module(path))
            };
            let Some(defining) = self.modules.get(module) else {
                return submodule();
            };
            let class = defining.classes.get(&(None, name.as_str()));
            let import = defining.imports.get(name.as_str());
            match (class, import) {
                (Some(class), Some((bound, _))) if class.item_range.start > *bound => {
                    return Some(Bound::Class(defining.path, class));
                }
                (Some(class), None) => return Some(Bound::Class(defining.path, class)),
                (_, Some((_, Import::Module(path)))) => return Some(Bound::Module(path.clone())),
                (_, Some((_, Import::Name(path, export)))) => {
                    target = (path.clone(), export.clone());
                }
                (None, None) => return submodule(),
            }
        }
        None
    }

    /// The class a base of `class`, written in `module` as a name or attribute path,
    /// names.
    fn base(
        &self,
        module: &[String],
        class: &SyntaxSymbol,
        written: &str,
    ) -> Option<(&'source str, &'source SyntaxSymbol)> {
        let defining = self.modules.get(module)?;
        let mut parts = written.split('.').map(str::trim);
        let first = parts.next()?;
        if !is_python_identifier(first) {
            return None;
        }
        // A class nested in another definition reads that scope first; the module
        // namespace answers otherwise.
        let mut bound = match class
            .container
            .as_deref()
            .and_then(|scope| defining.classes.get(&(Some(scope), first)))
        {
            Some(local) => Bound::Class(defining.path, local),
            None => self.lookup(module, first)?,
        };
        for part in parts {
            if !python_identifier_is_valid(part) {
                return None;
            }
            let Bound::Module(path) = bound else {
                return None;
            };
            bound = self.lookup(&path, part)?;
        }
        match bound {
            Bound::Class(path, class) => Some((path, class)),
            Bound::Module(_) => None,
        }
    }
}

/// Publishes, at their defining module, the members a public class of the package reaches
/// through a private class of another module.
pub(super) fn publish(
    selected: &[SelectedFile<'_>],
    established: &BTreeMap<&str, Vec<String>>,
    prepared: &mut PreparedModule,
) {
    let modules = selected
        .iter()
        .filter_map(|file| {
            let module = established.get(file.path.as_str())?;
            Some((module.clone(), Module::new(file, module)))
        })
        .collect::<BTreeMap<_, _>>();
    let steps = modules.values().map(|module| module.imports.len()).sum();
    let package = Package { modules, steps };
    let module_of = package
        .modules
        .iter()
        .map(|(module, held)| (held.path, module.as_slice()))
        .collect::<BTreeMap<_, _>>();
    let mut exports = package
        .modules
        .values()
        .map(|module| (module.path, PythonExports::new(module.source, module.facts)))
        .collect::<BTreeMap<_, _>>();
    let mut bases = BTreeMap::<(&str, &str), Vec<(&str, &SyntaxSymbol)>>::new();
    for (module, held) in &package.modules {
        for (class, written) in python_class_bases(held.source, held.facts) {
            if let Some(base) = package.base(module, class, written) {
                bases
                    .entry((held.path, class.qualified_name.as_str()))
                    .or_default()
                    .push(base);
            }
        }
    }
    let mut pending = package
        .modules
        .values()
        .flat_map(|module| {
            let exports = &exports[module.path];
            module
                .classes
                .values()
                .filter(|class| exports.is_public(class))
                .map(|class| (module.path, class.qualified_name.as_str()))
        })
        .collect::<Vec<_>>();
    let mut inherited = BTreeSet::<(&str, &str)>::new();
    while let Some(class) = pending.pop() {
        for &(path, base) in bases.get(&class).into_iter().flatten() {
            let reached = (path, base.qualified_name.as_str());
            if !exports[path].is_public(base) && inherited.insert(reached) {
                pending.push(reached);
            }
        }
    }
    let mut by_path = BTreeMap::<&str, Vec<&str>>::new();
    for (path, class) in inherited {
        by_path.entry(path).or_default().push(class);
    }
    for (path, classes) in by_path {
        let Some(module) = module_of
            .get(path)
            .and_then(|module| package.modules.get(*module))
        else {
            continue;
        };
        let Some(exports) = exports.get_mut(path) else {
            continue;
        };
        exports.inherit(classes);
        prepared
            .public_names
            .entry(path.to_owned())
            .or_default()
            .extend(exports.public_names(module.facts));
    }
}
