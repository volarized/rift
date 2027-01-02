//! Names a Python star import binds.
//!
//! `from module import *` binds the names `module.__all__` lists, or without the list every
//! name of the module without a leading underscore. A binding of the name after the star import
//! replaces it, and the star import replaces a binding before it.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use rift_syntax::{ByteRange, PythonKeyword, PythonName, StaticBinding, StaticBindingKind};

use super::super::{Binding, File, Index, Work};
use super::{Scope, written_module};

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

impl StarName<'_, '_> {
    /// What two star imports give of which either can run last: one module, or nothing that
    /// can be told.
    fn or_same(self, other: Self) -> Self {
        match (self, other) {
            (Self::None, name) | (name, Self::None) => name,
            (Self::Module(one), Self::Module(other))
                if one.document.path == other.document.path =>
            {
                Self::Module(one)
            }
            _ => Self::Unknown,
        }
    }
}

/// Whether a star import runs whenever its module does: it stands in no branch.
fn star_runs(star: &StaticBinding) -> bool {
    star.available_from == star.scope.start
}

/// The modules one read of a name asks for it through star imports.
#[derive(Default)]
struct Starred<'index, 'source> {
    /// Whether a star import of the module at a path binds the name. One that is still being
    /// read has no answer yet, so modules that star import each other end without one.
    answers: BTreeMap<&'index str, Option<bool>>,
    awaited: Option<(String, &'index File<'source>)>,
    /// Whether the read asks what a module gives others. Then a star import in a branch, which
    /// may not run, leaves a binding before it in place.
    is_passed_on: bool,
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
        self.python_star_walk(file, name, position, false, work)
    }

    /// [`Self::python_star`], with the answers of the modules read so far.
    fn python_star_through<'index>(
        &'index self,
        file: &File<'source>,
        name: &str,
        position: u64,
        starred: &mut Starred<'index, 'source>,
        work: &mut Work,
    ) -> StarName<'index, 'source> {
        let mut stars = file.python_star_imports().peekable();
        if stars.peek().is_none() {
            return StarName::None;
        }
        let own = file.python_held_bindings(name);
        // What a star import that may not run gives, when no other one gives the name.
        let mut possible = StarName::None;
        for star in stars {
            work.charge();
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
                break;
            }
            let runs = !starred.is_passed_on || star_runs(star);
            if !runs
                && own
                    .iter()
                    .any(|binding| binding.name.start < star.name.start)
            {
                continue;
            }
            let bound = self.python_star_name(file, star, starred);
            if matches!(bound, StarName::None) {
                continue;
            }
            possible = possible.or_same(bound);
            if runs || matches!(possible, StarName::Unknown) {
                break;
            }
        }
        possible
    }

    /// The star import that gives other modules the `name` of `file`, once it has run.
    pub(super) fn python_star_passed_on<'index>(
        &'index self,
        file: &File<'source>,
        name: &str,
        work: &mut Work,
    ) -> StarName<'index, 'source> {
        self.python_star_walk(file, name, file.python_end(), true, work)
    }

    /// An unanswered import pauses its caller. The placeholder in answers
    /// breaks cycles, and only the completed child can replace it.
    fn python_star_walk<'index>(
        &'index self,
        file: &File<'source>,
        name: &str,
        position: u64,
        is_passed_on: bool,
        work: &mut Work,
    ) -> StarName<'index, 'source> {
        let mut starred = Starred {
            is_passed_on,
            ..Starred::default()
        };
        let mut scratch = crate::resolution_budget::Scratch::new();
        let mut pending = Vec::<(String, &'index File<'source>)>::new();
        loop {
            if scratch.ready().is_none() {
                return StarName::Unknown;
            }
            if let Some((qualified, module)) = pending.last() {
                let result =
                    self.python_star_binds(qualified.as_str(), module, name, &mut starred, work);
                if starred.awaited.is_none() {
                    starred
                        .answers
                        .insert(module.document.path.as_str(), result);
                    pending.pop();
                    continue;
                }
            } else {
                let result = self.python_star_through(file, name, position, &mut starred, work);
                if starred.awaited.is_none() {
                    return result;
                }
            }
            let Some((qualified, module)) = starred.awaited.take() else {
                return StarName::Unknown;
            };
            if scratch
                .reserve(qualified.len() + 128, file.document.path.as_str(), name)
                .is_none()
            {
                return StarName::Unknown;
            }
            starred.answers.insert(module.document.path.as_str(), None);
            pending.push((qualified, module));
        }
    }

    /// What the star imports of `file` bind to `name` once the module has run.
    pub(super) fn python_star_export<'index>(
        &'index self,
        file: &File<'source>,
        name: &str,
        work: &mut Work,
    ) -> StarName<'index, 'source> {
        self.python_star(file, name, file.python_end(), work)
    }

    /// What one star import binds to `name`.
    fn python_star_name<'index>(
        &'index self,
        file: &File<'source>,
        star: &StaticBinding,
        starred: &mut Starred<'index, 'source>,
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
        let Some(qualified) = written_module(file, written) else {
            return StarName::Unknown;
        };
        let Some(module) = self
            .python
            .module_path(&qualified)
            .and_then(|path| self.files.names(path))
        else {
            return StarName::Unknown;
        };
        let path = module.document.path.as_str();
        let Some(&binds) = starred.answers.get(path) else {
            starred.awaited = Some((qualified, module));
            return StarName::Unknown;
        };
        match binds {
            Some(true) => StarName::Module(module),
            Some(false) => StarName::None,
            None => StarName::Unknown,
        }
    }

    /// Whether a star import of the module `qualified` binds `name`; `None` when nothing
    /// tells.
    fn python_star_binds<'index>(
        &'index self,
        qualified: &str,
        module: &'index File<'source>,
        name: &str,
        starred: &mut Starred<'index, 'source>,
        work: &mut Work,
    ) -> Option<bool> {
        if module.python_module_unread() {
            return None;
        }
        // An edit of the list reaches the readers that asked for its name, so it is asked for
        // before the list is read.
        let list = module.python_held_bindings(PythonName::All.as_str());
        if module.document.facts.has_errors()
            && list
                .iter()
                .any(|binding| module.blocked(binding.name.start))
        {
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
        if !list.is_empty() {
            return None;
        }
        if name.starts_with('_') {
            return Some(false);
        }
        // A star import of the module after its own binding replaces it.
        match self.python_star_through(module, name, module.python_end(), starred, work) {
            StarName::None => {}
            StarName::Module(_) => return Some(true),
            StarName::Unknown => return None,
        }
        if !module.python_module_bindings(name).is_empty() {
            return Some(true);
        }
        // A function that declares the name `global` can bind it.
        if module.python_globals.contains_key(name) {
            return None;
        }
        // A star import of a package binds each submodule an earlier import loaded.
        self.module_value(&format!("{qualified}.{name}"))
            .is_none()
            .then_some(false)
    }
}

impl<'source> File<'source> {
    /// The position every statement of the file stands before.
    fn python_end(&self) -> u64 {
        u64::try_from(self.document.source.len()).unwrap_or(u64::MAX)
    }

    /// Where a read of the module's `name` sees what a star import of the module binds to it:
    /// once the last module statement that binds the name has run.
    pub(in crate::static_resolution) fn python_star_read(&self, name: &str) -> Option<u64> {
        let bindings = self.python_module_bindings(name);
        bindings.iter().map(|binding| binding.available_from).max()
    }

    /// Whether a star import that runs with the module stands after `binding`, one of its own.
    pub(super) fn python_star_follows(&self, binding: &StaticBinding) -> bool {
        self.python_star_imports().any(|star| {
            star.name.start > binding.name.start && star_runs(star) && Scope::of(self, star).module
        })
    }

    /// Orders the star imports among the bindings by name, the last one first.
    pub(in crate::static_resolution) fn index_python_stars(&mut self) {
        let named = self.by_name.rows.get(PythonKeyword::Star.as_str());
        let named = named.into_iter().flatten().copied();
        let mut stars = named
            .filter(|binding| {
                matches!(
                    binding.kind,
                    StaticBindingKind::PythonImport { export: None, .. }
                )
            })
            .collect::<Vec<_>>();
        stars.sort_unstable_by_key(|star| Reverse(star.name.start));
        self.python_stars = stars;
    }

    /// The star imports of a Python file, the last one first.
    pub(in crate::static_resolution) fn python_star_imports(
        &self,
    ) -> impl Iterator<Item = &'source StaticBinding> {
        self.by_name.record(PythonKeyword::Star.as_str());
        self.python_stars.iter().copied()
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
