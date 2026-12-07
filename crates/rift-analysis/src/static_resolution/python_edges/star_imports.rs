//! Names a Python star import binds.
//!
//! `from module import *` binds the names `module.__all__` lists, or without the list every
//! name of the module without a leading underscore. A binding of the name after the star import
//! replaces it, and the star import replaces a binding before it.

use rift_syntax::{ByteRange, PythonKeyword, PythonName, StaticBinding, StaticBindingKind};

use super::super::{Binding, File, Index, Work};
use super::{EdgePythonModules, Scope};

/// What a read of a Python name selects once the star imports of its scope are weighed.
pub(in crate::static_resolution) enum Read<'index, 'source> {
    /// A binding of the scope binds the name last.
    Binding(&'source StaticBinding),
    /// The star import of this selected module binds the name last.
    Star(&'index File<'source>),
    /// No scope the read reaches binds the name.
    Missing,
    /// The work ended, or nothing tells what binds the name.
    Blocked,
}

/// What the star imports of a module bind to one name a read reaches.
pub(super) enum StarName<'index, 'source> {
    /// No star import binds the name there.
    None,
    /// The star import of this selected module binds the name last.
    Module(&'index File<'source>),
    /// A star import can bind the name, and nothing tells to what.
    Unknown,
}

impl<'source> Index<'source> {
    /// The binding or star import a read of `name` at `position` selects.
    pub(in crate::static_resolution) fn python_read<'index>(
        &'index self,
        file: &File<'source>,
        name: &str,
        position: u64,
        work: &mut Work,
    ) -> Read<'index, 'source> {
        let selected = match self.python_scope_read(file, name, position, work) {
            Binding::Found(binding) => Some(binding),
            Binding::Missing => None,
            Binding::Blocked => return Read::Blocked,
        };
        if let Some(binding) = selected.filter(|binding| !Scope::of(file, binding).module) {
            return Read::Binding(binding);
        }
        match self.python_star(file, name, position, work) {
            StarName::None => selected.map_or(Read::Missing, Read::Binding),
            StarName::Module(module) => Read::Star(module),
            StarName::Unknown => Read::Blocked,
        }
    }

    /// What the star imports of `file` bind to a read of the module's `name` at `position`,
    /// past the module's own bindings of it.
    pub(super) fn python_star<'index>(
        &'index self,
        file: &File<'source>,
        name: &str,
        position: u64,
        work: &mut Work,
    ) -> StarName<'index, 'source> {
        let mut stars = file.python_star_imports().collect::<Vec<_>>();
        if stars.is_empty() {
            return StarName::None;
        }
        stars.sort_unstable_by_key(|star| std::cmp::Reverse(star.name.start));
        let own = file.python_held_bindings(name);
        for star in stars {
            if !work.charge() {
                return StarName::Unknown;
            }
            let scope = Scope::of(file, star);
            if !scope.module {
                // A star import is valid in a module alone, so nothing tells what one in
                // another scope binds.
                if scope.range.contains(position) {
                    return StarName::Unknown;
                }
                continue;
            }
            let ordered = file.python_ordered(scope, position);
            if ordered && star.name.start >= position {
                continue;
            }
            // A binding after the star import that ran before the read replaces it.
            if own.iter().any(|binding| {
                binding.name.start > star.name.start && (!ordered || binding.name.start < position)
            }) {
                return StarName::None;
            }
            match self.python_star_name(file, star, name, work) {
                StarName::None => {}
                bound => return bound,
            }
        }
        StarName::None
    }

    /// What the star imports of `file` bind to `name` once the module has run.
    pub(super) fn python_star_export<'index>(
        &'index self,
        file: &File<'source>,
        name: &str,
        work: &mut Work,
    ) -> StarName<'index, 'source> {
        let end = u64::try_from(file.document.source.len()).unwrap_or(u64::MAX);
        self.python_star(file, name, end, work)
    }

    /// What one star import binds to `name`.
    fn python_star_name<'index>(
        &'index self,
        file: &File<'source>,
        star: &StaticBinding,
        name: &str,
        work: &mut Work,
    ) -> StarName<'index, 'source> {
        let StaticBindingKind::PythonImport {
            module,
            export: None,
        } = star.kind
        else {
            return StarName::Unknown;
        };
        let Some(written) = file
            .text(module)
            .filter(|written| !written.bytes().all(|byte| byte == b'.'))
        else {
            return StarName::Unknown;
        };
        let Some(qualified) = EdgePythonModules::name(file, written) else {
            return StarName::Unknown;
        };
        let Some(module) = self
            .edge_python
            .path(&qualified)
            .and_then(|path| self.files.get(path))
        else {
            return StarName::Unknown;
        };
        match self.python_star_binds(&qualified, module, name, work) {
            Some(true) => StarName::Module(module),
            Some(false) => StarName::None,
            None => StarName::Unknown,
        }
    }

    /// Whether a star import of the module `qualified` binds `name`; `None` when nothing
    /// tells.
    fn python_star_binds(
        &self,
        qualified: &str,
        module: &File<'source>,
        name: &str,
        work: &mut Work,
    ) -> Option<bool> {
        if module.document.facts.has_errors() || module.blocked(0, work) {
            return None;
        }
        // A binding without a module source belongs to `__all__`: the first names the list,
        // the others its entries.
        let mut listed = module
            .document
            .facts
            .export_bindings()
            .unwrap_or_default()
            .iter()
            .filter(|binding| binding.source.is_none());
        if listed.next().is_some() {
            return Some(listed.any(|binding| {
                binding
                    .exported
                    .is_some_and(|exported| module.text(exported) == Some(name))
            }));
        }
        if !module
            .python_held_bindings(PythonName::All.as_str())
            .is_empty()
        {
            return None;
        }
        if name.starts_with('_') {
            return Some(false);
        }
        let last = module
            .python_module_bindings(name)
            .iter()
            .map(|binding| binding.name.start)
            .max();
        // A star import of the module after its own binding can replace it, and a function
        // that declares the name `global` can bind it.
        if module
            .python_star_imports()
            .any(|star| last.is_none_or(|last| star.name.start > last))
            || (last.is_none() && module.python_globals.contains_key(name))
        {
            return None;
        }
        if last.is_some() {
            return Some(true);
        }
        // A star import of a package binds each submodule an earlier import loaded.
        self.module_value(&format!("{qualified}.{name}"))
            .is_none()
            .then_some(false)
    }
}

impl<'source> File<'source> {
    /// Where a read of the module's `name` sees what a star import of the module binds to it:
    /// once the last module statement that binds the name has run.
    pub(in crate::static_resolution) fn python_star_read(&self, name: &str) -> Option<u64> {
        let bindings = self.python_module_bindings(name);
        bindings.iter().map(|binding| binding.available_from).max()
    }

    /// The star imports of a Python file.
    pub(in crate::static_resolution) fn python_star_imports(
        &self,
    ) -> impl Iterator<Item = &'source StaticBinding> {
        self.by_name
            .get(PythonKeyword::Star.as_str())
            .into_iter()
            .flatten()
            .copied()
            .filter(|binding| {
                matches!(
                    binding.kind,
                    StaticBindingKind::PythonImport { export: None, .. }
                )
            })
    }

    /// The ranges whose bindings nothing tells. The scope of a star import is none of them:
    /// a read of each name weighs the star import on its own.
    pub(in crate::static_resolution) fn unsupported(
        &self,
    ) -> impl Iterator<Item = &'source ByteRange> {
        let mut stars = self
            .python_star_imports()
            .map(|star| star.scope)
            .collect::<Vec<_>>();
        self.facts
            .unsupported_bindings()
            .iter()
            .filter(move |range| {
                let star = stars.iter().position(|scope| scope == *range);
                star.map(|star| stars.swap_remove(star)).is_none()
            })
    }
}
