//! Explicit Python re-exports resolved against captured module declarations.

use std::collections::{BTreeMap, BTreeSet};

use rift_protocol::identity::{SymbolAddress, SymbolPath};
use rift_protocol::index::python_identifier_is_valid;
use rift_syntax::{ShippedLanguage, SyntaxExportBinding, SyntaxExportKind};

use super::super::{ExportBinding, PreparedModule, SelectedFile, typescript};
use super::cache::FileModule;
use crate::{ModulePlacementInput, PackageSource};

type Target<'source> = (&'source [String], &'source str);
type Definition = (SymbolAddress, String, String);

/// One name a file re-exports, with what the file itself decides about it.
#[derive(Debug)]
pub(in crate::analyzer::module) struct Reexport {
    binding: SyntaxExportBinding,
    name: String,
    target_module: Vec<String>,
    target_name: String,
    /// The address of the alias at the importing module, when one spells it.
    identity: Option<SymbolAddress>,
}

impl Reexport {
    pub(super) fn retained<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (binding, tracker) = self.binding.get_heap_size_with_tracker(tracker);
        let (target, tracker) = self.target_module.get_heap_size_with_tracker(tracker);
        let (identity, tracker) = self.identity.get_heap_size_with_tracker(tracker);
        (
            [
                binding,
                target,
                identity,
                self.name.capacity(),
                self.target_name.capacity(),
            ]
            .into_iter()
            .fold(0usize, usize::saturating_add),
            tracker,
        )
    }
}

/// One re-export with the path and the module of its file.
type Request<'files> = (&'files str, &'files [String], &'files Reexport);

/// The module Python imports can name a captured file by, from its own `anchors`.
pub(super) fn established_module(
    file: &SelectedFile<'_>,
    source: PackageSource<'_>,
    anchors: &BTreeMap<String, SymbolAddress>,
) -> Option<Vec<String>> {
    if file.syntax.language() != &ShippedLanguage::Python.language()
        || source
            .source_unit()
            .is_some_and(|unit| unit.key().as_str() != file.path.as_str())
    {
        return None;
    }
    Some(importable_namespace(&anchors.get(".")?.path())?.to_vec())
}

/// The logical module components that Python imports can name.
pub(crate) fn importable_namespace(path: &SymbolPath) -> Option<&[String]> {
    let namespace = path.module();
    (!path.is_file()
        && path.declarations().is_empty()
        && namespace
            .iter()
            .all(|part| python_identifier_is_valid(part)))
    .then_some(namespace)
}

/// Whether the file at `path` is a package's own module, `__init__.py` or its stub.
pub(super) fn is_package_file(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_some_and(|name| matches!(name, "__init__.py" | "__init__.pyi"))
}

/// Leading dots climb from the importing package without passing its top level.
pub(crate) fn python_import_target(
    module: &[String],
    is_package: bool,
    written: &str,
) -> Option<Vec<String>> {
    let rest = written.trim_start_matches('.');
    let dots = written.len() - rest.len();
    let mut target = if dots == 0 {
        Vec::new()
    } else {
        let package = if is_package {
            module
        } else {
            module.split_last()?.1
        };
        if dots > package.len() {
            return None;
        }
        package[..package.len().checked_sub(dots - 1)?].to_vec()
    };
    if !rest.is_empty() {
        for part in rest.split('.') {
            if !python_identifier_is_valid(part) {
                return None;
            }
            target.push(part.to_owned());
        }
    }
    (!target.is_empty()).then_some(target)
}

/// The re-exports `file` states as `module`.
pub(super) fn requests(
    input: &ModulePlacementInput<'_>,
    file: &SelectedFile<'_>,
    module: &[String],
    unresolved: &mut bool,
) -> Vec<Reexport> {
    let is_package = is_package_file(file.path.as_str());
    let spelled = |range: Option<rift_syntax::ByteRange>| {
        let range = range?;
        file.source
            .get(usize::try_from(range.start).ok()?..usize::try_from(range.end).ok()?)
    };
    let mut requests = Vec::new();
    // A statement that lists one name twice re-exports it once.
    let mut listed = BTreeSet::new();
    for binding in file.syntax.export_bindings().unwrap_or_default() {
        if binding.kind != SyntaxExportKind::Named {
            continue;
        }
        let (Some(target_name), Some(name), Some(written)) = (
            spelled(binding.local),
            spelled(binding.exported),
            spelled(binding.source),
        ) else {
            continue;
        };
        if !listed.insert((binding.range, name, target_name)) {
            continue;
        }
        let Some(target_module) = python_import_target(module, is_package, written) else {
            *unresolved = true;
            continue;
        };
        requests.push(Reexport {
            binding: binding.clone(),
            name: name.to_owned(),
            target_module,
            target_name: target_name.to_owned(),
            identity: alias_identity(input, module, name),
        });
    }
    requests
}

fn declaration(
    target: Target<'_>,
    modules: &BTreeMap<Vec<String>, &str>,
    prepared: &PreparedModule,
) -> Option<Definition> {
    let path = *modules.get(target.0)?;
    let identity = prepared.anchors.get(path)?.get(target.1)?;
    Some((identity.clone(), path.to_owned(), target.1.to_owned()))
}

/// The selected submodule a package name imports when the package itself defines no such
/// name, as `from package import name` does.
fn submodule(
    target: Target<'_>,
    modules: &BTreeMap<Vec<String>, &str>,
    prepared: &PreparedModule,
) -> Option<Definition> {
    let mut module = target.0.to_vec();
    module.push(target.1.to_owned());
    declaration((module.as_slice(), "."), modules, prepared)
}

/// Each target is followed once and cached, including cycles and absent targets.
/// A chain takes at most the recorded re-export count plus its defining target.
/// A target that names neither a declaration nor another re-export, including a
/// package's re-export of its own submodule, falls back to that selected submodule.
fn resolve<'source>(
    mut target: Target<'source>,
    modules: &BTreeMap<Vec<String>, &str>,
    reexported: &BTreeMap<Target<'source>, Target<'source>>,
    resolved: &mut BTreeMap<Target<'source>, Option<Definition>>,
    prepared: &PreparedModule,
) -> Option<Definition> {
    let mut followed = Vec::new();
    let mut defined = None;
    for _ in 0..=reexported.len() {
        if let Some(known) = resolved.get(&target) {
            defined.clone_from(known);
            break;
        }
        resolved.insert(target, None);
        followed.push(target);
        if let Some(declared) = declaration(target, modules, prepared) {
            defined = Some(declared);
            break;
        }
        match reexported.get(&target) {
            Some(next) if *next != target => target = *next,
            _ => {
                defined = submodule(target, modules, prepared);
                break;
            }
        }
    }
    for target in followed {
        resolved.insert(target, defined.clone());
    }
    defined
}

/// The address `name` has as an alias of `module`.
fn alias_identity(
    input: &ModulePlacementInput<'_>,
    module: &[String],
    name: &str,
) -> Option<SymbolAddress> {
    let identity = crate::PackageAnalyzer::symbol_address(
        input.namespace(),
        &ShippedLanguage::Python.language(),
        &SymbolPath::declaration(module.to_vec(), vec![name.to_owned()]),
    )
    .ok()?;
    SymbolAddress::parse(identity.as_str()).ok()
}

fn export(
    input: &ModulePlacementInput<'_>,
    (path, _, request): Request<'_>,
    defined: Definition,
    declared: &BTreeSet<&SymbolAddress>,
) -> Option<ExportBinding> {
    let (target, target_path, target_qualified_name) = defined;
    let identity = request.identity.clone()?;
    if identity == target || declared.contains(&identity) {
        return None;
    }
    Some(ExportBinding {
        target_owner: input.namespace().address_namespace(),
        target_range: None,
        path: path.to_owned(),
        binding: request.binding.clone(),
        identity,
        target,
        target_path,
        target_ordinal: 0,
        target_qualified_name,
        name: request.name.clone(),
        qualified_name: request.name.clone(),
    })
}

/// Places aliases at their importing module and retains their defining declaration.
///
/// `files` are the selected Python files the import roots place, in selection order. Only
/// a package publishes the names its public classes `inherit`.
pub(in crate::analyzer::module) fn prepare(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    files: &[(&str, std::sync::Arc<FileModule>)],
    inherit: bool,
    prepared: &mut PreparedModule,
) {
    let mut modules = BTreeMap::new();
    let mut imports = Vec::<Request<'_>>::new();
    // An alias takes no address a file of its own module declares; no other module, and no
    // other language, spells that address.
    let mut declaring = BTreeMap::<&[String], Vec<&FileModule>>::new();
    for (path, file) in files {
        declaring.entry(file.module()).or_default().push(file);
        let Some(module) = file.established() else {
            continue;
        };
        prepared.unresolved_exports |= file.unresolved();
        imports.extend(
            file.reexports()
                .iter()
                .map(|request| (*path, module, request)),
        );
        modules.insert(module.to_vec(), *path);
    }
    if inherit {
        let established = files
            .iter()
            .filter_map(|(path, file)| Some((*path, file.established()?.to_vec())))
            .collect::<BTreeMap<_, _>>();
        super::inherited::publish(selected, &established, prepared);
    }
    let reexported = imports
        .iter()
        .map(|(_, module, request)| {
            (
                (*module, request.name.as_str()),
                (
                    request.target_module.as_slice(),
                    request.target_name.as_str(),
                ),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut declared = BTreeMap::<&[String], BTreeSet<&SymbolAddress>>::new();
    let mut resolved = BTreeMap::new();
    let mut exports = Vec::new();
    for (path, module, request) in imports.iter().copied() {
        let target = (
            request.target_module.as_slice(),
            request.target_name.as_str(),
        );
        let Some(defined) = resolve(target, &modules, &reexported, &mut resolved, prepared) else {
            prepared.unresolved_exports = true;
            continue;
        };
        let declared = declared.entry(module).or_insert_with(|| {
            declaring
                .get(module)
                .into_iter()
                .flatten()
                .flat_map(|file| file.anchors().values())
                .collect()
        });
        exports.extend(export(input, (path, module, request), defined, declared));
    }
    let conflicts = typescript::conflicting_export_identities(&exports);
    prepared.unresolved_exports |= !conflicts.is_empty();
    exports.retain(|export| !conflicts.contains(export.identity.as_str()));
    prepared.exports.extend(exports);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reexport_cycles_stay_unresolved_and_reuse_the_recorded_targets() {
        let first = vec!["first".to_owned()];
        let second = vec!["second".to_owned()];
        let a = (first.as_slice(), "Reader");
        let b = (second.as_slice(), "Reader");
        let reexported = BTreeMap::from([(a, b), (b, a)]);
        let mut resolved = BTreeMap::new();
        let prepared = PreparedModule::default();
        let modules = BTreeMap::new();
        assert!(resolve(a, &modules, &reexported, &mut resolved, &prepared).is_none());
        assert_eq!(resolved.len(), 2);
        assert!(resolve(b, &modules, &reexported, &mut resolved, &prepared).is_none());
        assert_eq!(resolved.len(), 2);
    }
}
