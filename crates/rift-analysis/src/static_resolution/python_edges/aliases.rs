//! Class objects held by unchanged, bare-name Python module aliases.

use rift_protocol::read::SymbolKind;
use rift_syntax::{StaticBinding, StaticBindingKind};

use super::super::replay::python::{Alias, AliasTarget};
use super::super::{File, Index, Target, Work};
use super::Value;

impl<'source> Index<'source> {
    /// What each name that the module `file` binds once, to another name, is assigned.
    /// Ordered by the name. A name whose chain ends without a class has no row.
    pub(in crate::static_resolution) fn python_alias_links(
        &self,
        file: &File<'source>,
        work: &mut Work,
    ) -> Vec<Alias> {
        let mut links = Vec::new();
        for binding in file.facts.bindings() {
            work.charge();
            if matches!(binding.kind, StaticBindingKind::PythonAlias { .. })
                && file.python_module_binding(binding)
                && let Some(name) = file.text(binding.name)
                && let Some(target) = self.python_one_alias_link(file, binding, work)
                && let Some(target) = alias_target(target)
            {
                let name = name.into();
                links.push(Alias { name, target });
            }
        }
        links.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        links
    }

    /// The class an unchanged module alias holds, through any further aliases.
    ///
    /// The table finds an alias by its name. It has a row only where the file binds the name
    /// once, so it is asked only when that binding is the declaration itself.
    pub(super) fn python_alias_class(&self, alias: Target<'source>) -> Option<Target<'source>> {
        let place = alias.symbol.name_range?;
        let declaring = self.files.declaring(alias)?;
        let name = declaring.text(place)?;
        let [binding] = declaring.by_name.get(name)?.as_slice() else {
            return None;
        };
        if binding.name != place || !matches!(binding.kind, StaticBindingKind::PythonAlias { .. }) {
            return None;
        }
        let class = self.python.alias_class(alias.file.path.as_str(), name)?;
        let file = self.files.names(&class.path)?;
        let symbol = file
            .named(&class.qualified_name)
            .find(|symbol| symbol.declaration_ordinal == class.ordinal)?;
        Some(Target {
            file: file.document,
            symbol,
        })
    }

    fn python_one_alias_link(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let StaticBindingKind::PythonAlias { value } = binding.kind else {
            return None;
        };
        if self.python_unchanged_module_binding(file, file.text(binding.name)?)? != binding {
            return None;
        }
        let name = file.text(value)?;
        let source = self.python_unchanged_module_binding(file, name)?;
        match source.kind {
            StaticBindingKind::Local | StaticBindingKind::PythonAlias { .. } => {}
            StaticBindingKind::PythonImport {
                export: Some(_), ..
            } => {
                let (path, name) = self.python.follow(file.document.path.as_str(), name)?;
                self.python_unchanged_module_binding(self.files.get(path)?, name)?;
            }
            _ => return None,
        }
        match work.python_lookup(|work| self.python_name(file, value, work))? {
            Value::Symbol(target) => Some(target),
            _ => None,
        }
    }

    pub(super) fn python_unchanged_module_binding(
        &self,
        file: &File<'source>,
        name: &str,
    ) -> Option<&'source StaticBinding> {
        let [binding] = file.by_name.get(name)?.as_slice() else {
            return None;
        };
        (file.python_module_binding(binding)
            && !file.python_globals.contains_key(name)
            && !self.python.writes_to(name))
        .then_some(*binding)
    }
}

/// How a module alias states what it is assigned. A callable or a module holds no class and
/// leads no further.
fn alias_target(target: Target<'_>) -> Option<AliasTarget> {
    let kinds = &target.symbol.kinds;
    let leads_on = !kinds.contains(&SymbolKind::Constructible);
    if leads_on && (kinds.contains(&SymbolKind::Callable) || kinds.contains(&SymbolKind::Module)) {
        return None;
    }
    Some(AliasTarget {
        path: target.file.path.as_str().into(),
        qualified_name: target.symbol.qualified_name.as_str().into(),
        ordinal: target.symbol.declaration_ordinal,
        leads_on,
    })
}
