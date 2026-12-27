//! Class objects held by unchanged, bare-name Python module aliases.

use std::collections::BTreeMap;

use rift_protocol::read::SymbolKind;
use rift_syntax::{ByteRange, StaticBinding, StaticBindingKind};

use super::super::replay::python::{Alias, AliasTarget};
use super::super::{File, Index, Target, Work};
use super::Value;

impl<'source> Index<'source> {
    /// What each name of the module that `file` assigns another name to is assigned.
    pub(in crate::static_resolution) fn python_alias_links(
        &self,
        file: &File<'source>,
        work: &mut Work,
    ) -> Vec<Alias> {
        let mut links = BTreeMap::<ByteRange, Option<AliasTarget>>::new();
        for binding in file.facts.bindings() {
            work.charge();
            if matches!(binding.kind, StaticBindingKind::PythonAlias { .. })
                && file.python_module_binding(binding)
            {
                let target = self.python_one_alias_link(file, binding, work);
                links.insert(binding.name, target.and_then(alias_target));
            }
        }
        links
            .into_iter()
            .map(|(name, target)| Alias { name, target })
            .collect()
    }

    /// The class an unchanged module alias holds, through any further aliases.
    ///
    /// The table finds an alias by its place, which moves with every edit above it. So it is
    /// asked only for a name that is assigned another one, as each of its rows is about.
    pub(super) fn python_alias_class(&self, alias: Target<'source>) -> Option<Target<'source>> {
        let name = alias.symbol.name_range?;
        let declaring = self.files.declaring(alias)?;
        let Some(StaticBindingKind::PythonAlias { .. }) = declaring.python_values.get(&name.end)
        else {
            return None;
        };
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
    let alias = if kinds.contains(&SymbolKind::Constructible) {
        None
    } else if kinds.contains(&SymbolKind::Callable) || kinds.contains(&SymbolKind::Module) {
        return None;
    } else {
        Some(target.symbol.name_range?)
    };
    Some(AliasTarget {
        path: target.file.path.as_str().into(),
        qualified_name: target.symbol.qualified_name.as_str().into(),
        ordinal: target.symbol.declaration_ordinal,
        alias,
    })
}
