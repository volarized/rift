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
use super::exports::python_import_target;
use crate::analyzer::{
    PythonExports, is_python_identifier, python_class_bases, python_classes, python_scoped_class,
};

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
    imports: BTreeMap<&'source str, Import>,
}

impl<'source> Module<'source> {
    fn new(file: &SelectedFile<'source>, module: &[String]) -> Self {
        let source = file.source;
        let is_package = file
            .path
            .as_str()
            .rsplit('/')
            .next()
            .is_some_and(|name| matches!(name, "__init__.py" | "__init__.pyi"));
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
            imports.insert(name, import);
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
}

impl<'source> Package<'source> {
    /// What `name` binds in `module`, following each import to the module that defines it.
    /// A name the module defines or imports comes first; a submodule answers otherwise, as
    /// `from package import name` falls back to `package.name`. Each step follows one
    /// import, so a chain ends within the package's import count, cycles included.
    fn lookup(&self, module: &[String], name: &str) -> Option<Bound<'source>> {
        let mut target = (module.to_vec(), name.to_owned());
        let steps = self
            .modules
            .values()
            .map(|module| module.imports.len())
            .sum::<usize>();
        for _ in 0..=steps {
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
            if let Some(class) = defining.classes.get(&(None, name.as_str())) {
                return Some(Bound::Class(defining.path, class));
            }
            match defining.imports.get(name.as_str()) {
                Some(Import::Module(path)) => return Some(Bound::Module(path.clone())),
                Some(Import::Name(path, export)) => target = (path.clone(), export.clone()),
                None => return submodule(),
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
        let mut bound = match python_scoped_class(&defining.classes, class, first) {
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
    let package = Package {
        modules: selected
            .iter()
            .filter_map(|file| {
                let module = established.get(file.path.as_str())?;
                Some((module.clone(), Module::new(file, module)))
            })
            .collect(),
    };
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
