//! Runtime modules reached from an exact private import in the same archive.

use rift_protocol::language::ShippedLanguage;
use rift_syntax::{EcmaScriptExtension, EcmaScriptWellKnownName};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rift_core::ReferenceRole;
use rift_syntax::{ByteRange, StaticBindingKind};

use super::super::super::{Loader, ModuleType, binding_name, observations};
use super::{
    NestedManifest, PackageFiles, PackageMetadata, PackageRoutes, PackageScopes, ProjectPath,
    SelectedFile, is_foreign, nearest_scope, selected_source_is_valid,
};
use crate::{EnclosingDefinitions, static_resolution::commonjs_literal_require};

pub(super) fn modules(
    files: &PackageFiles<'_>,
    selected: &[SelectedFile<'_>],
    foreign: &BTreeSet<String>,
    imports: &PackageRoutes,
    scopes: &PackageScopes<'_>,
    metadata: &PackageMetadata,
) -> BTreeSet<ProjectPath> {
    let mut available = BTreeMap::new();
    let mut pending = BTreeSet::new();
    for file in selected.iter().filter(|file| checked(files, file)) {
        let path = file.path.as_str();
        match nearest_scope(path, scopes) {
            None if file.source.contains('#') => {
                let Some(loader) = loader(file, metadata.module_type) else {
                    continue;
                };
                pending.extend(
                    specifiers(file, loader)
                        .into_iter()
                        .filter(|specifier| imports.exact.contains_key(specifier.as_str()))
                        .filter_map(|specifier| {
                            imports.destination(
                                &specifier,
                                super::super::super::ModuleReader::Node(loader),
                                super::super::super::ConfiguredConditions::Known(&[]),
                                || {},
                            )
                        }),
                );
            }
            Some((scope, Some(manifest))) if is_foreign(path, foreign) => {
                if let Some(loader) = nested_loader(file, manifest) {
                    available.insert(file.path, (file, scope, loader));
                }
            }
            _ => {}
        }
    }
    let mut reached = BTreeSet::new();
    while let Some(path) = pending.pop_first() {
        let Some(&(file, scope, loader)) = available.get(&path) else {
            continue;
        };
        if !reached.insert(path.clone()) {
            continue;
        }
        for relative in specifiers(file, loader) {
            let Some(target) = files.relative_runtime(&path, &relative, loader) else {
                continue;
            };
            if available
                .get(&target)
                .is_some_and(|&(_, target_scope, _)| target_scope == scope)
                && !reached.contains(&target)
            {
                pending.insert(target);
            }
        }
    }
    reached
}

fn checked(files: &PackageFiles<'_>, file: &SelectedFile<'_>) -> bool {
    ShippedLanguage::of(file.syntax.language()) == Some(ShippedLanguage::JavaScript)
        && file.syntax.declaration_syntax_complete()
        && selected_source_is_valid(files, file)
}

pub(super) fn nested_loader(file: &SelectedFile<'_>, manifest: &NestedManifest) -> Option<Loader> {
    loader(file, manifest.module_type)
}

pub(super) fn loader(file: &SelectedFile<'_>, module_type: Option<ModuleType>) -> Option<Loader> {
    let path = file.path.as_str();
    let extension = Path::new(path).extension()?.to_str()?;
    match EcmaScriptExtension::parse(&path[path.len() - extension.len() - 1..]) {
        Some(EcmaScriptExtension::Cjs) => Some(Loader::CommonJs),
        Some(EcmaScriptExtension::Mjs) => Some(Loader::Module),
        Some(EcmaScriptExtension::Js) => match module_type {
            Some(ModuleType::Module) => Some(Loader::Module),
            None if file.syntax.static_facts()?.has_javascript_module_syntax() => {
                Some(Loader::Module)
            }
            None | Some(ModuleType::CommonJs) => Some(Loader::CommonJs),
            Some(_) => None,
        },
        _ => None,
    }
}

pub(super) fn specifiers(file: &SelectedFile<'_>, loader: Loader) -> BTreeSet<String> {
    let Some(facts) = file.syntax.static_facts() else {
        return BTreeSet::new();
    };
    let mut modules = BTreeSet::new();
    match loader {
        Loader::Module => {
            let imports = facts.bindings().iter().filter_map(|binding| {
                let (StaticBindingKind::JavaScriptImport { module, .. }
                | StaticBindingKind::JavaScriptEdgeNamespace { module }) = binding.kind
                else {
                    return None;
                };
                binding_name(file.source, module)
            });
            let reexports = file
                .syntax
                .export_bindings()
                .unwrap_or_default()
                .iter()
                .filter(|binding| binding.container.is_none())
                .filter_map(|binding| {
                    observations::literal_module_name(file.source, binding.source?)
                });
            modules.extend(imports.chain(reexports));
            modules.extend(
                facts
                    .unbound_imports()
                    .iter()
                    .filter_map(|&(_, module, require)| {
                        if require {
                            return None;
                        }
                        binding_name(file.source, module?)
                    }),
            );
        }
        Loader::CommonJs => {
            let is_require = |name: ByteRange| {
                binding_name(file.source, name).as_deref()
                    == Some(EcmaScriptWellKnownName::Require.as_str())
            };
            if facts.assignments().iter().copied().any(is_require) {
                return modules;
            }
            let scopes = EnclosingDefinitions::new(
                facts
                    .bindings()
                    .iter()
                    .filter(|binding| is_require(binding.name))
                    .map(|binding| binding.scope)
                    .chain(facts.unsupported_bindings().iter().copied())
                    .map(|range| (range.start, range.end, ())),
            );
            let available = |range: ByteRange| scopes.resolve(range.start, range.end).is_none();
            modules.extend(facts.bindings().iter().filter_map(|binding| {
                let StaticBindingKind::JavaScriptRequire {
                    require, module, ..
                } = binding.kind
                else {
                    return None;
                };
                available(require)
                    .then(|| binding_name(file.source, module))
                    .flatten()
            }));
            modules.extend(facts.unbound_imports().iter().filter_map(
                |&(site, module, require)| {
                    if !require || !available(site) {
                        return None;
                    }
                    binding_name(file.source, module?)
                },
            ));
            let arguments = facts
                .references()
                .iter()
                .filter(|reference| reference.role == ReferenceRole::Import)
                .map(|reference| reference.target)
                .collect::<BTreeSet<_>>();
            if !arguments.is_empty() {
                modules.extend(
                    facts
                        .calls()
                        .iter()
                        .filter(|call| {
                            arguments.contains(&call.range) && available(call.callee_range)
                        })
                        .filter_map(|call| commonjs_literal_require(file.source, call))
                        .filter_map(|module| binding_name(file.source, module)),
                );
            }
        }
    }
    modules
}
