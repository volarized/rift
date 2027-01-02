//! TypeScript and JavaScript module identities from captured package metadata.

use rift_syntax::ShippedLanguage;
use rift_syntax::{EcmaScriptExtension, EcmaScriptSymbolKind as Kind};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::sync::Arc;

use rift_core::{ProjectPath, constants::PROJECT_PATH_BYTES_MAX};
use rift_protocol::identity::{SymbolAddress, SymbolNamespace, SymbolPath};
use rift_protocol::read::SymbolKind;
use rift_syntax::{
    ByteRange, EcmaScriptNodeKind, EcmaScriptPackageCondition, LogicalDeclaration,
    ScopedIdentityAnchors, SyntaxExportBinding, SyntaxExportKind, SyntaxFacts, SyntaxSymbol,
};
use serde::{Deserialize, Deserializer, de};

use super::{ExportBinding, PreparedModule, SelectedFile};
use crate::ModulePlacementInput;

mod builds;
pub(crate) mod cache;
pub(crate) mod commonjs;
mod compiler_options;
mod entry;
mod internal_modules;
mod observations;
mod resolution;
mod scoped_assignment_properties;
mod scoped_returns;

pub(crate) use compiler_options::{
    ImportKind, MappedPaths, ModuleReader, PackageLookup, PackageOptions,
};
use entry::Entry;
pub(super) use entry::build_paths;
pub(crate) use entry::{
    Manifest, PACKAGE_MANIFEST, PackageFileField, PackageFileFields, PackageFiles, folder_path,
    manifest_directory, nested_runtime_candidates, package_file_candidates,
};
#[cfg(test)]
pub(crate) use resolution::{CONFIG_PARSES, PROGRAM_WORK};
pub(crate) use resolution::{
    NPM_LOCK, ResolutionModes, configuration_sources, states_no_configuration,
};

/// The shipped ECMAScript entry language of a physical module.
fn module_language(language: &rift_protocol::read::Language) -> Option<ShippedLanguage> {
    let shipped = rift_syntax::ShippedLanguage::of(language)?;
    shipped
        .is_ecmascript()
        .then_some(if shipped.is_typescript() {
            ShippedLanguage::TypeScript
        } else {
            ShippedLanguage::JavaScript
        })
}

/// The dependents of the package manifest among the ECMAScript files of `documents`, which are
/// all that the preparation of these files states in `dependents`.
pub(crate) fn manifest_dependents(
    dependents: &BTreeMap<String, BTreeSet<String>>,
    documents: &[&crate::IndexedFile],
) -> Arc<BTreeMap<String, BTreeSet<String>>> {
    let is_ecmascript = |path: &str| {
        documents
            .binary_search_by(|document| document.path().as_str().cmp(path))
            .is_ok_and(|at| module_language(documents[at].syntax().language()).is_some())
    };
    let files = dependents
        .get(PACKAGE_MANIFEST)
        .into_iter()
        .flatten()
        .filter(|path| is_ecmascript(path))
        .cloned()
        .collect::<BTreeSet<_>>();
    let stated = (!files.is_empty()).then(|| (PACKAGE_MANIFEST.to_owned(), files));
    Arc::new(stated.into_iter().collect())
}

pub(super) fn manifest_path(directory: &str) -> String {
    if directory.is_empty() {
        PACKAGE_MANIFEST.into()
    } else {
        format!("{directory}/{PACKAGE_MANIFEST}")
    }
}

pub(super) fn changed_metadata_paths(
    input: &ModulePlacementInput<'_>,
    selected: &BTreeSet<ProjectPath>,
) -> BTreeSet<ProjectPath> {
    if !selected
        .iter()
        .any(|path| path.as_str() == PACKAGE_MANIFEST)
    {
        return BTreeSet::new();
    }
    let Some(metadata) = captured_metadata(input) else {
        return BTreeSet::new();
    };
    [ShippedLanguage::JavaScript, ShippedLanguage::TypeScript]
        .into_iter()
        .filter_map(|language| entry_path(&metadata, language))
        .collect()
}

/// Establishes declarations in an entry module from captured owner and metadata.
/// Conditional targets no static consumer selects and uncaptured module roots remain unresolved.
pub(super) fn prepare(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
) -> PreparedModule {
    let (mut prepared, _) = prepare_with(input, selected, |_, file, prepared| {
        let module = format!("./{}", file.path.as_str());
        prepare_file(input, file, &module, prepared);
    });
    ScopedCheck::of(&prepared, |_, _, _| true).apply(&mut prepared);
    prepared
}

/// Prepares one selected file an entry names, recording it as a dependent of the manifest.
fn prepare_entry_file(
    input: &ModulePlacementInput<'_>,
    files: &PackageFiles<'_>,
    file: &SelectedFile<'_>,
    module: &str,
    prepared: &mut PreparedModule,
) {
    if !selected_source_is_valid(files, file) {
        return;
    }
    Arc::make_mut(&mut prepared.binding_dependents)
        .entry(PACKAGE_MANIFEST.into())
        .or_default()
        .insert(file.path.as_str().to_owned());
    prepare_file(input, file, module, prepared);
}

fn prepare_with(
    input: &ModulePlacementInput<'_>,
    selected: &[SelectedFile<'_>],
    local_file: impl FnMut(usize, &SelectedFile<'_>, &mut PreparedModule),
) -> (PreparedModule, Option<BTreeSet<String>>) {
    let metadata = captured_metadata(input);
    let mut prepared = PreparedModule::default();
    // Every entry of the package is decided over the files captured once here.
    let mut files = rift_tracing::traced!(
        component = "analysis",
        operation = "analysis.typescript_package_files",
        { PackageFiles::captured(input) }
    );
    files.observe_placement(input);
    let mut observed = BTreeMap::new();
    // Each file an entry names, with a module or without one the entries settle.
    let mut groups = builds::Groups::default();
    let mut entry_files = BTreeSet::new();
    if let Some(metadata) = &metadata {
        let mut aliases = BTreeMap::new();
        let mut walk = builds::Walk::new(input);
        let mut entries =
            [ShippedLanguage::TypeScript, ShippedLanguage::JavaScript].map(|language| {
                let has_files = selected
                    .iter()
                    .any(|file| module_language(file.syntax.language()) == Some(language));
                let (modules, unresolved) = entry_modules(
                    &files,
                    metadata,
                    language,
                    has_files,
                    &mut aliases,
                    &mut walk,
                );
                prepared.unresolved_exports |=
                    unresolved && (has_files || language != ShippedLanguage::TypeScript);
                (language, modules)
            });
        if matches!(input.namespace(), SymbolNamespace::Package { manager, .. } if manager == "npm")
        {
            if let Some(discovered) = walk.discover(input, &files, metadata, selected) {
                groups = discovered;
                groups.choose_declarations(&mut entries[0].1, &mut aliases);
            } else {
                prepared.unresolved_exports = true;
            }
        }
        // The file an admitted observation names holds its module before any file the
        // manifest alone names. Select the holder before either placement pass.
        let imported =
            observations::import_builds(input, &files, metadata, selected, &entries[1].1);
        observed = observations::observed_files(input, &files, metadata, selected, &imported);
        let entries = entries.map(|(language, modules)| {
            let kept = modules
                .into_iter()
                .filter(|(path, module)| {
                    module.as_deref().is_none_or(|module| {
                        observed
                            .get(&(language, module))
                            .is_none_or(|files| files.contains(path))
                    })
                })
                .collect::<BTreeMap<_, _>>();
            (language, kept)
        });
        for (language, modules) in &entries {
            entry_files.extend(modules.keys().map(|path| (*language, path.clone())));
        }
        place_entries(
            input,
            &files,
            selected,
            &entries,
            &mut aliases,
            &mut prepared,
        );
        prepare_ambient_modules(input, &files, selected, &mut prepared);
        map_declared_types(&files, metadata, selected, &mut prepared);
    }
    prepare_node_builtins(input, &files, selected, &mut prepared);
    observations::prepare(
        input,
        &files,
        metadata.as_ref(),
        selected,
        &observed,
        &mut prepared,
    );
    if let Some(metadata) = &metadata {
        internal_modules::prepare(
            input,
            &files,
            metadata,
            &entry_files,
            selected,
            &mut prepared,
        );
    }
    if let Some(metadata) = &metadata {
        observations::join_path_builds(input, &files, metadata, selected, &observed, &mut prepared);
    }
    prepare_local_files(input, &files, selected, &mut prepared, local_file);
    prepare_relative_augmentations(input, &files, selected, &mut prepared);
    groups.place(selected, &mut prepared);
    (prepared, files.placement_queries())
}

fn place_entries(
    input: &ModulePlacementInput<'_>,
    files: &PackageFiles<'_>,
    selected: &[SelectedFile<'_>],
    entries: &[(ShippedLanguage, BTreeMap<ProjectPath, Option<String>>)],
    aliases: &mut BTreeMap<(ShippedLanguage, ProjectPath), Vec<String>>,
    prepared: &mut PreparedModule,
) {
    let inventory = selected
        .iter()
        .filter_map(|file| {
            module_language(file.syntax.language()).map(|language| (file.path, language))
        })
        .collect::<BTreeSet<_>>();
    for (language, modules) in entries {
        if selected
            .iter()
            .any(|file| module_language(file.syntax.language()) == Some(*language))
        {
            prepared.unresolved_exports |= modules
                .keys()
                .any(|path| !inventory.contains(&(path, *language)));
        }
    }
    for file in selected {
        let Some(module) = entries
            .iter()
            .find(|(language, _)| module_language(file.syntax.language()) == Some(*language))
            .and_then(|(_, modules)| modules.get(file.path))
            .and_then(Option::as_deref)
        else {
            continue;
        };
        prepare_entry_file(input, files, file, module, prepared);
        if let Some(language) = module_language(file.syntax.language())
            && let Some(names) = aliases.remove(&(language, file.path.clone()))
        {
            place_module_aliases(input, file, names, prepared);
        }
    }
}

fn prepare_node_builtins(
    input: &ModulePlacementInput<'_>,
    files: &PackageFiles<'_>,
    selected: &[SelectedFile<'_>],
    prepared: &mut PreparedModule,
) {
    if matches!(input.namespace(), SymbolNamespace::Runtime { runtime } if runtime == "node")
        && ShippedLanguage::of(input.language()) == Some(ShippedLanguage::JavaScript)
        && input.modules().is_empty()
    {
        for file in selected {
            if !crate::static_resolution::is_declaration_file(file.path.as_str())
                || !selected_source_is_valid(files, file)
            {
                continue;
            }
            let mut anchors = declaration_anchors(input, file, None);
            let mut mappings = BTreeMap::new();
            anchors.retain(|name, anchor| {
                let Some(identity) = crate::static_resolution::node_builtin_address(anchor) else {
                    return false;
                };
                mappings.insert(
                    name.clone(),
                    LogicalDeclaration {
                        identity,
                        language: ShippedLanguage::JavaScript.language(),
                    },
                );
                true
            });
            if !anchors.is_empty() {
                prepared
                    .anchors
                    .insert(file.path.as_str().to_owned(), anchors.into());
                prepared
                    .mappings
                    .insert(file.path.as_str().to_owned(), mappings);
            }
        }
    }
}

fn prepare_local_files(
    input: &ModulePlacementInput<'_>,
    files: &PackageFiles<'_>,
    selected: &[SelectedFile<'_>],
    prepared: &mut PreparedModule,
    local_file: impl FnMut(usize, &SelectedFile<'_>, &mut PreparedModule),
) {
    rift_tracing::traced!(
        component = "analysis",
        operation = "analysis.typescript_local_namespace",
        {
            if input.namespace().is_local() {
                prepare_relative_files(files, selected, prepared, local_file);
            }
        }
    );
}

/// Names what relative module augmentations declare by the module each one augments.
///
/// TypeScript's checker resolves an augmentation's name from its containing file
/// (`mergeModuleAugmentation` calls `resolveExternalModuleName` on `moduleAugmentation.name`).
/// An augmentation whose module resolves to no file holding a module takes no identity.
#[rift_tracing::timed("analysis.typescript_augmentations", component = "analysis")]
fn prepare_relative_augmentations(
    input: &ModulePlacementInput<'_>,
    files: &PackageFiles<'_>,
    selected: &[SelectedFile<'_>],
    prepared: &mut PreparedModule,
) {
    for file in selected {
        if !ShippedLanguage::of(file.syntax.language()).is_some_and(ShippedLanguage::is_typescript)
            || !selected_source_is_valid(files, file)
        {
            continue;
        }
        let augmentations = relative_augmentations(file)
            .filter_map(|(symbol, name)| {
                let target = files.relative_type_module(file.path, &name)?;
                let module = prepared.anchors.get(target.as_str())?.get(".")?;
                let module = SymbolAddress::parse(module.as_str()).ok()?.path().clone();
                Some((symbol.qualified_name.clone(), module))
            })
            .collect::<BTreeMap<_, _>>();
        if augmentations.is_empty() {
            continue;
        }
        let declared = declaration_anchors_in(input, file, None, &BTreeSet::new(), &augmentations)
            .into_iter()
            .filter(|(name, _)| {
                augmentations.keys().any(|module| {
                    name.strip_prefix(module.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
                })
            })
            .collect::<Vec<_>>();
        if !declared.is_empty() {
            let anchors = prepared
                .anchors
                .entry(file.path.as_str().to_owned())
                .or_default();
            Arc::make_mut(anchors).extend(declared);
        }
    }
}

/// The top-level relative module augmentations of a file, `declare module './x'`, with their
/// module names. As TypeScript's `collectModuleReferences` does, only an external module
/// augments a module; in a script the declaration is a global ambient module, which may not
/// name a relative module (error 2436).
fn relative_augmentations<'file>(
    file: &SelectedFile<'file>,
) -> impl Iterator<Item = (&'file SyntaxSymbol, String)> {
    let module = !internal_modules::is_script(file);
    let (syntax, source) = (file.syntax, file.source);
    syntax
        .symbols()
        .iter()
        .filter(move |_| module)
        .filter_map(move |symbol| {
            declared_module_name(symbol, source)
                .filter(|name| is_relative_module_name(name))
                .map(|name| (symbol, name))
        })
}

/// Whether a module name is resolved relative to its file, as TypeScript's
/// `isExternalModuleNameRelative` decides: `pathIsRelative` or `isRootedDiskPath`.
fn is_relative_module_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    matches!(name, "." | "..")
        || ["./", "../", ".\\", "..\\"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
        || matches!(bytes.first(), Some(b'/' | b'\\'))
        || (bytes.first().is_some_and(u8::is_ascii_alphabetic) && bytes.get(1) == Some(&b':'))
}

/// The package entries and observation passes have already claimed their selected files.
fn prepare_relative_files(
    files: &PackageFiles<'_>,
    selected: &[SelectedFile<'_>],
    prepared: &mut PreparedModule,
    mut local_file: impl FnMut(usize, &SelectedFile<'_>, &mut PreparedModule),
) {
    for (position, file) in selected.iter().enumerate() {
        let language = file.syntax.language();
        let supported = ShippedLanguage::of(language).is_some_and(ShippedLanguage::is_ecmascript);
        if supported
            && !prepared.anchors.contains_key(file.path.as_str())
            && selected_source_is_valid(files, file)
        {
            local_file(position, file, prepared);
        }
    }
}

// Equal identities share the owner, language and namespace. Escaped declaration names
// cannot contain `#`, so the first `#` starts the fragment.
pub(crate) fn scope_prefix(identity: &SymbolAddress) -> Option<&str> {
    let wire = identity.as_str();
    wire.strip_prefix("rift://symbol/")?;
    // The fragment names the declaration; everything before it names the namespace.
    Some(
        wire.split_once('#')
            .map_or(wire, |(namespace, _)| namespace),
    )
}

/// What the check of the scoped identities read, and the names it refused.
///
/// The check compares identities across every file of the tree and nothing else: where a
/// name stands in its file is no part of it. While each file states the same names with the
/// same identities, the check decides the same.
#[derive(Debug, Default)]
struct ScopedCheck {
    anchors: super::Anchors,
    scoped: BTreeMap<String, Arc<ScopedIdentityAnchors>>,
    exported: Vec<SymbolAddress>,
    /// The refused names of each file.
    refused: BTreeMap<String, Vec<String>>,
}

impl ScopedCheck {
    fn of(
        prepared: &PreparedModule,
        may_own: impl Fn(&str, &Arc<BTreeMap<String, SymbolAddress>>, &HashSet<&str>) -> bool,
    ) -> Self {
        if prepared.scoped_anchors.is_empty() {
            return Self::default();
        }
        Self::reading(prepared, refused_scoped_identities(prepared, may_own))
    }

    /// The check that read `prepared` and refused the `refused` names.
    fn reading(prepared: &PreparedModule, refused: BTreeMap<String, Vec<String>>) -> Self {
        Self {
            refused,
            anchors: prepared.anchors.clone(),
            scoped: prepared.scoped_anchors.clone(),
            exported: prepared
                .exports
                .iter()
                .map(|binding| binding.identity.clone())
                .collect(),
        }
    }

    /// Whether `prepared` states what this check read. The files no edit reached hold the
    /// same allocations and are equal without a look at them.
    fn holds_for(&self, prepared: &PreparedModule) -> bool {
        if prepared.scoped_anchors.is_empty() && self.scoped.is_empty() {
            return true;
        }
        same_in_every_file(
            &self.scoped,
            &prepared.scoped_anchors,
            same_scoped_identities,
        ) && same_in_every_file(&self.anchors, &prepared.anchors, PartialEq::eq)
            && self
                .exported
                .iter()
                .eq(prepared.exports.iter().map(|binding| &binding.identity))
    }

    /// The check of `prepared`, made from this one by checking the changed modules again.
    ///
    /// Two names have one identity only inside one module, whose files share a scope. So a
    /// changed file reaches the files of its own scopes, before and after, and no other.
    /// `scope_of` answers the one scope of a file where it is known. `None` when a file with
    /// names of several modules has one of a changed module: then every file is checked.
    fn after<'a>(
        &self,
        prepared: &'a PreparedModule,
        scope_of: impl Fn(&str, &Arc<BTreeMap<String, SymbolAddress>>) -> Option<&'a str>,
    ) -> Option<Self> {
        if self.anchors.is_empty() || prepared.scoped_anchors.is_empty() {
            return None;
        }
        let scopes = self.changed_scopes(prepared)?;
        let mut part = PreparedModule::default();
        for (path, anchors) in &prepared.anchors {
            let identities = || identities_of(&prepared.anchors, &prepared.scoped_anchors, path);
            let Some(scope) = scope_of(path, anchors).or_else(|| common_scope(identities())) else {
                if identities()
                    .any(|id| scope_prefix(id).is_none_or(|scope| scopes.contains(scope)))
                {
                    return None;
                }
                continue;
            };
            if scopes.contains(scope) {
                part.anchors.insert(path.clone(), Arc::clone(anchors));
                if let Some(scoped) = prepared.scoped_anchors.get(path) {
                    part.scoped_anchors.insert(path.clone(), Arc::clone(scoped));
                }
            }
        }
        part.exports = prepared
            .exports
            .iter()
            .filter(|export| {
                scope_prefix(&export.identity).is_none_or(|scope| scopes.contains(scope))
            })
            .cloned()
            .collect();
        let mut refused = self.refused.clone();
        refused.retain(|path, _| {
            prepared.anchors.contains_key(path) && !part.anchors.contains_key(path)
        });
        refused.extend(refused_scoped_identities(&part, |_, _, _| true));
        Some(Self::reading(prepared, refused))
    }

    /// The scopes of the files and exports that differ in `prepared`, those they had here
    /// included. `None` when a changed file has names in several.
    fn changed_scopes<'a>(&'a self, prepared: &'a PreparedModule) -> Option<BTreeSet<&'a str>> {
        let mut changed = changed_files(
            &self.scoped,
            &prepared.scoped_anchors,
            same_scoped_identities,
        );
        changed.extend(changed_files(
            &self.anchors,
            &prepared.anchors,
            PartialEq::eq,
        ));
        let mut scopes = BTreeSet::new();
        for path in changed {
            for (anchors, scoped) in [
                (&self.anchors, &self.scoped),
                (&prepared.anchors, &prepared.scoped_anchors),
            ] {
                let mut identities = identities_of(anchors, scoped, path).peekable();
                if identities.peek().is_some() {
                    scopes.insert(common_scope(identities)?);
                }
            }
        }
        // The exports stand in the order of their files: an edit changes one run of them.
        let held = self.exported.iter().collect::<Vec<_>>();
        let now = prepared
            .exports
            .iter()
            .map(|export| &export.identity)
            .collect::<Vec<_>>();
        let first = held
            .iter()
            .zip(&now)
            .take_while(|(held, now)| held == now)
            .count();
        let (held, now) = (&held[first..], &now[first..]);
        let last = held
            .iter()
            .rev()
            .zip(now.iter().rev())
            .take_while(|(held, now)| held == now)
            .count();
        let (held, now) = (&held[..held.len() - last], &now[..now.len() - last]);
        for identity in held.iter().chain(now).copied() {
            scopes.insert(scope_prefix(identity)?);
        }
        Some(scopes)
    }

    /// Takes the refused names out of `prepared`.
    fn apply(&self, prepared: &mut PreparedModule) {
        for (path, names) in &self.refused {
            let Some(scoped) = prepared.scoped_anchors.get_mut(path) else {
                continue;
            };
            if names.len() == scoped.len() {
                prepared.scoped_anchors.remove(path);
                continue;
            }
            let scoped = Arc::make_mut(scoped);
            for name in names {
                scoped.remove(name);
            }
        }
    }
}

/// Whether both maps scope the same names and give them the same identities.
fn same_scoped_identities(held: &ScopedIdentityAnchors, now: &ScopedIdentityAnchors) -> bool {
    held.len() == now.len()
        && held
            .iter()
            .zip(now)
            .all(|((held_name, held), (name, now))| {
                held_name == name && held.values().eq(now.values())
            })
}

/// Every identity the file at `path` states.
fn identities_of<'a>(
    anchors: &'a super::Anchors,
    scoped: &'a BTreeMap<String, Arc<ScopedIdentityAnchors>>,
    path: &str,
) -> impl Iterator<Item = &'a SymbolAddress> {
    let named = anchors.get(path).into_iter();
    let scoped = scoped.get(path).into_iter();
    named
        .flat_map(|anchors| anchors.values())
        .chain(scoped.flat_map(|scoped| scoped.values().flat_map(BTreeMap::values)))
}

/// The scope all `identities` have, or `None` for several scopes or no identity.
fn common_scope<'a>(mut identities: impl Iterator<Item = &'a SymbolAddress>) -> Option<&'a str> {
    let scope = scope_prefix(identities.next()?)?;
    identities
        .all(|identity| scope_prefix(identity) == Some(scope))
        .then_some(scope)
}

/// The files only one of the maps holds, and those with another value by `same`.
fn changed_files<'a, V>(
    held: &'a BTreeMap<String, Arc<V>>,
    now: &'a BTreeMap<String, Arc<V>>,
    same: impl Fn(&V, &V) -> bool,
) -> BTreeSet<&'a str> {
    let changed = now.iter().filter(|(path, now)| {
        held.get(*path)
            .is_none_or(|held| !Arc::ptr_eq(held, now) && !same(held, now))
    });
    let gone = held.keys().filter(|path| !now.contains_key(*path));
    changed
        .map(|(path, _)| path)
        .chain(gone)
        .map(String::as_str)
        .collect()
}

/// Whether both maps hold the same files, each with the same value by `same`.
fn same_in_every_file<V>(
    held: &BTreeMap<String, Arc<V>>,
    now: &BTreeMap<String, Arc<V>>,
    same: impl Fn(&V, &V) -> bool,
) -> bool {
    held.len() == now.len()
        && held
            .iter()
            .zip(now)
            .all(|((held_path, held), (path, now))| {
                held_path == path && (Arc::ptr_eq(held, now) || same(held, now))
            })
}

/// The names of each file whose scoped identities another declaration shares. A file with
/// no scoped name left is named as well.
#[rift_tracing::timed("analysis.typescript_scoped_identities", component = "analysis")]
fn refused_scoped_identities(
    prepared: &PreparedModule,
    may_own: impl Fn(&str, &Arc<BTreeMap<String, SymbolAddress>>, &HashSet<&str>) -> bool,
) -> BTreeMap<String, Vec<String>> {
    // Only an original or override mentioned by a scoped group can disqualify it.
    // A path can be skipped only when its established namespace excludes every candidate.
    let mut candidates = HashSet::new();
    for (path, groups) in &prepared.scoped_anchors {
        for (name, overrides) in groups.iter() {
            candidates.extend(overrides.values());
            if let Some(original) = prepared
                .anchors
                .get(path)
                .and_then(|anchors| anchors.get(name))
            {
                candidates.insert(original);
            }
        }
    }
    let candidate_scopes = candidates
        .iter()
        .filter_map(|id| scope_prefix(id))
        .collect();
    let mut owners = BTreeMap::<&SymbolAddress, Option<&str>>::new();
    for (path, anchors) in &prepared.anchors {
        if !may_own(path, anchors, &candidate_scopes) {
            continue;
        }
        for identity in anchors
            .values()
            .filter(|identity| candidates.contains(*identity))
        {
            owners
                .entry(identity)
                .and_modify(|owner| {
                    if *owner != Some(path.as_str()) {
                        *owner = None;
                    }
                })
                .or_insert(Some(path.as_str()));
        }
    }
    let aliases = prepared
        .exports
        .iter()
        .map(|binding| &binding.identity)
        .filter(|identity| candidates.contains(*identity))
        .collect::<BTreeSet<_>>();
    let mut physical_groups = BTreeMap::<SymbolAddress, usize>::new();
    for groups in prepared.scoped_anchors.values() {
        for group in groups.values() {
            for identity in group.values().collect::<BTreeSet<_>>() {
                *physical_groups.entry(identity.clone()).or_default() += 1;
            }
        }
    }
    let anchors = &prepared.anchors;
    let refused_in = |(path, scoped): (&String, &Arc<ScopedIdentityAnchors>)| {
        let accepted = |name: &String, overrides: &BTreeMap<usize, SymbolAddress>| {
            let Some(anchors) = anchors.get(path) else {
                return false;
            };
            let unique = if let Some(original) = anchors.get(name) {
                owners.get(original).copied().flatten() == Some(path.as_str())
            } else {
                // A private literal key has a physical identity in each body and no
                // common name that a bare use could resolve.
                overrides
                    .values()
                    .all(|identity| physical_groups.get(identity) == Some(&1))
            };
            unique
                && overrides
                    .values()
                    .all(|identity| !owners.contains_key(identity) && !aliases.contains(identity))
        };
        let refused = scoped
            .iter()
            .filter(|(name, overrides)| !accepted(name, overrides))
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        (refused.len() == scoped.len() || !refused.is_empty()).then(|| (path.clone(), refused))
    };
    prepared
        .scoped_anchors
        .iter()
        .filter_map(refused_in)
        .collect()
}

/// Names what the files of a package declare in ambient modules.
fn prepare_ambient_modules(
    input: &ModulePlacementInput<'_>,
    files: &PackageFiles<'_>,
    selected: &[SelectedFile<'_>],
    prepared: &mut PreparedModule,
) {
    if !matches!(input.namespace(), SymbolNamespace::Package { .. }) {
        return;
    }
    for file in selected {
        if ShippedLanguage::of(file.syntax.language()).is_some_and(ShippedLanguage::is_typescript)
            && selected_source_is_valid(files, file)
        {
            let ambient = declaration_anchors(input, file, None);
            if !ambient.is_empty() {
                let anchors = prepared
                    .anchors
                    .entry(file.path.as_str().to_owned())
                    .or_default();
                std::sync::Arc::make_mut(anchors).extend(ambient);
            }
        }
    }
}

fn prepare_file(
    input: &ModulePlacementInput<'_>,
    file: &SelectedFile<'_>,
    module: &str,
    prepared: &mut PreparedModule,
) -> bool {
    let anchors = declaration_anchors(input, file, Some(module));
    prepare_named_file(input, file, module, anchors.into(), prepared)
}

/// Prepares a file whose names have `anchors` already.
fn prepare_named_file(
    input: &ModulePlacementInput<'_>,
    file: &SelectedFile<'_>,
    module: &str,
    anchors: Arc<BTreeMap<String, SymbolAddress>>,
    prepared: &mut PreparedModule,
) -> bool {
    let class_members = internal_modules::class_member_identities(file, &anchors);
    prepare_anchors(input, file, module, anchors, class_members, prepared)
}

fn prepare_anchors(
    input: &ModulePlacementInput<'_>,
    file: &SelectedFile<'_>,
    module: &str,
    mut anchors: Arc<BTreeMap<String, SymbolAddress>>,
    class_members: ScopedIdentityAnchors,
    prepared: &mut PreparedModule,
) -> bool {
    let mut scoped = internal_modules::private_local_identities(file, &anchors, false);
    scoped.extend(class_members);
    if input.release_version().is_some()
        && matches!(
            input.namespace(),
            rift_protocol::identity::SymbolNamespace::Package { .. }
        )
    {
        place_scoped_function_parameters(file, Arc::make_mut(&mut anchors), &scoped);
        scoped_returns::place(file, &anchors, &mut scoped);
        scoped_assignment_properties::place(file, &anchors, &mut scoped);
    }
    if let Some(previous) = prepared.anchors.get(file.path.as_str()) {
        let is_same = *previous == anchors;
        prepared.unresolved_exports |= !is_same;
        return is_same;
    }
    let (exports, unresolved) = export_bindings(input.namespace(), file, module, &anchors);
    if !scoped.is_empty() {
        prepared
            .scoped_anchors
            .insert(file.path.as_str().to_owned(), scoped.into());
    }
    prepared.unresolved_exports |= unresolved;
    prepared.exports.extend(exports);
    prepared
        .anchors
        .insert(file.path.as_str().to_owned(), anchors);
    true
}

fn place_scoped_function_parameters(
    file: &SelectedFile<'_>,
    anchors: &mut BTreeMap<String, SymbolAddress>,
    scopes: &rift_syntax::ScopedIdentityAnchors,
) {
    if scopes.is_empty()
        || ShippedLanguage::of(file.syntax.language()) != Some(ShippedLanguage::JavaScript)
    {
        return;
    }
    let Some(facts) = file.syntax.static_facts() else {
        return;
    };
    let owners = file
        .syntax
        .symbols()
        .iter()
        .filter_map(|symbol| {
            let placements = scopes.get(&symbol.qualified_name)?;
            let name = symbol.name_range?;
            let identity = placements
                .get(&symbol.declaration_ordinal)
                .or_else(|| anchors.get(&symbol.qualified_name))?;
            Some((name, (symbol.item_range, identity.clone())))
        })
        .collect::<BTreeMap<_, _>>();
    let mut owner_count = BTreeMap::<&SymbolAddress, usize>::new();
    for (_, identity) in owners.values() {
        *owner_count.entry(identity).or_default() += 1;
    }
    let sites = facts
        .parameters()
        .iter()
        .map(|site| (site.name, site))
        .collect::<BTreeMap<_, _>>();
    let mut occupied = anchors.values().cloned().collect::<BTreeSet<_>>();
    for parameter in file
        .syntax
        .symbols()
        .iter()
        .filter(|symbol| symbol.is_javascript_scoped_function_parameter())
    {
        let Some(site) = parameter.name_range.and_then(|name| sites.get(&name)) else {
            continue;
        };
        let Some((function, identity)) = site.owner.and_then(|name| owners.get(&name)) else {
            continue;
        };
        if *function != site.function || owner_count.get(identity) != Some(&1) {
            continue;
        }
        let Ok(identity) = identity.with_path(&identity.path().child(parameter.name.clone()))
        else {
            continue;
        };
        if occupied.insert(identity.clone()) {
            anchors.insert(parameter.qualified_name.clone(), identity);
        }
    }
}

fn has_local_named_binding(bindings: &[SyntaxExportBinding]) -> bool {
    bindings
        .iter()
        .any(|binding| binding.kind == SyntaxExportKind::Named && binding.source.is_none())
}

/// Resolves same-module aliases through recorded declaration and export facts.
fn export_bindings(
    owner: &SymbolNamespace,
    file: &SelectedFile<'_>,
    module: &str,
    anchors: &BTreeMap<String, SymbolAddress>,
) -> (Vec<ExportBinding>, bool) {
    let Some(bindings) = file.syntax.export_bindings() else {
        return (Vec::new(), true);
    };
    if !has_local_named_binding(bindings) {
        // Only a local named binding can consult this file's declaration targets.
        return (Vec::new(), !bindings.is_empty());
    }
    let Ok(module) = super::address::symbol_address(
        owner,
        file.syntax.language(),
        &SymbolPath::module_specifier(module, Vec::new()),
    ) else {
        return (Vec::new(), true);
    };
    let module = module.path();
    let mut exports = Vec::new();
    let mut unresolved = false;
    let targets = declaration_targets(file.syntax, anchors);
    let export_ranges = owned_exports(file, anchors);
    let anchor_identities = anchors
        .values()
        .map(SymbolAddress::as_str)
        .collect::<BTreeSet<_>>();
    for binding in bindings {
        if binding.kind != SyntaxExportKind::Named || binding.source.is_some() {
            unresolved = true;
            continue;
        }
        let names = |range: Option<ByteRange>| range.and_then(|r| binding_name(file.source, r));
        let (Some(local), Some(name)) = (names(binding.local), names(binding.exported)) else {
            unresolved = true;
            continue;
        };
        if binding.local == binding.exported && export_ranges.contains(&binding.local) {
            continue;
        }
        let Some(target) = targets
            .get(&(binding.container.clone(), local))
            .copied()
            .flatten()
        else {
            unresolved = true;
            continue;
        };
        let Ok(target_identity) = SymbolAddress::parse(target.1.as_str()) else {
            unresolved = true;
            continue;
        };
        let target_path = target_identity.path();
        let declarations = target_path.declarations();
        if binding.container.is_some()
            && declarations
                .last()
                .map_or_else(|| target_path.specifier() == name, |last| last == &name)
        {
            // A declaration of an ambient module exports its own name.
            continue;
        }
        let Some((_, containers)) = declarations
            .split_last()
            .filter(|_| target_path.module() == module.module())
        else {
            unresolved = true;
            continue;
        };
        let path = target_path
            .with_declarations(containers.to_vec())
            .child(name.clone());
        let Ok(identity) = target_identity.with_path(&path) else {
            unresolved = true;
            continue;
        };
        if &identity == target.1 {
            continue;
        }
        if anchor_identities.contains(identity.as_str()) {
            unresolved = true;
            continue;
        }
        let qualified_name = binding
            .container
            .as_ref()
            .map_or_else(|| name.clone(), |container| format!("{container}.{name}"));
        exports.push(ExportBinding {
            target_owner: owner.address_namespace(),
            path: file.path.as_str().to_owned(),
            binding: binding.clone(),
            identity,
            target: target.1.clone(),
            target_path: file.path.as_str().to_owned(),
            target_ordinal: 0,
            target_qualified_name: target.0.qualified_name.clone(),
            target_range: Some(target.0.item_range),
            name,
            qualified_name,
        });
    }
    let refused = conflicting_export_identities(&exports);
    unresolved |= !refused.is_empty();
    exports.retain(|export| !refused.contains(export.identity.as_str()));
    (exports, unresolved)
}

/// The names an export gives to a declaration published under another owner: a property of
/// an exported object literal under that object, and an assignment that shares its name
/// with a declaration under `exports`.
fn owned_exports(
    file: &SelectedFile<'_>,
    anchors: &BTreeMap<String, SymbolAddress>,
) -> BTreeSet<Option<ByteRange>> {
    file.syntax
        .symbols()
        .iter()
        .filter(|symbol| {
            (symbol.syntax_element_kind == Some(EcmaScriptNodeKind::Pair.as_str())
                || symbol.container.as_deref() == Some(EXPORTS_NAME))
                && anchors.contains_key(&symbol.qualified_name)
        })
        .map(|symbol| symbol.name_range)
        .collect()
}

pub(crate) fn conflicting_export_identities(exports: &[ExportBinding]) -> BTreeSet<String> {
    let mut targets = BTreeMap::<&str, Option<&SymbolAddress>>::new();
    for export in exports {
        match targets.entry(export.identity.as_str()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Some(&export.target));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if *entry.get() != Some(&export.target) {
                    entry.insert(None);
                }
            }
        }
    }
    targets
        .into_iter()
        .filter(|(_, target)| target.is_none())
        .map(|(identity, _)| identity.to_owned())
        .collect()
}

fn binding_name(source: &str, range: ByteRange) -> Option<String> {
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    binding_name_from_token(source.get(start..end)?)
}

pub(crate) fn binding_name_from_token(token: &str) -> Option<String> {
    if token.starts_with('"') {
        return serde_json::from_str(token).ok();
    }
    if let Some(inner) = token
        .strip_prefix('\'')
        .and_then(|token| token.strip_suffix('\''))
    {
        return (!inner.contains(['\\', '\''])).then(|| inner.to_owned());
    }
    (!token.is_empty()
        && !token
            .chars()
            .any(|character| character.is_whitespace() || "(){}[]=;".contains(character)))
    .then(|| token.to_owned())
}

fn declaration_targets<'facts>(
    syntax: &'facts SyntaxFacts,
    anchors: &'facts BTreeMap<String, SymbolAddress>,
) -> BTreeMap<(Option<String>, String), Option<DeclarationTarget<'facts>>> {
    let mut targets = BTreeMap::new();
    for symbol in syntax.symbols() {
        if symbol.is_ecmascript_package_binding() {
            continue;
        }
        let Some(identity) = anchors.get(&symbol.qualified_name) else {
            continue;
        };
        let key = (symbol.container.clone(), symbol.name.clone());
        match targets.entry(key) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(Some((symbol, identity)));
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if entry.get().map(|(_, previous)| previous) != Some(identity) {
                    entry.insert(None);
                }
            }
        }
    }
    targets
}

/// Whether `file` is a captured source of the input with ECMAScript facts. Selection proves
/// the file is the captured one, and the index keys its facts by the file's identity.
fn selected_source_is_valid(files: &PackageFiles<'_>, file: &SelectedFile<'_>) -> bool {
    ShippedLanguage::of(file.syntax.language()).is_some_and(ShippedLanguage::is_ecmascript)
        && file.syntax.parsed_from(file.syntax_source())
        && files.contains_source(file.path)
}

/// Whether the selected package manifest permits `CommonJS` resolution of `.js` files.
pub(crate) fn checked_commonjs_package(input: &ModulePlacementInput<'_>) -> bool {
    captured_metadata(input)
        .is_some_and(|metadata| matches!(metadata.module_type, None | Some(ModuleType::CommonJs)))
}

#[derive(Default)]
pub(crate) struct JavaScriptModulePaths<'input> {
    pub(crate) scopes: BTreeSet<&'input str>,
    pub(crate) routes: BTreeSet<&'input str>,
}

/// JavaScript files whose captured manifest establishes their module scope, export or command.
pub(crate) fn checked_javascript_module_paths<'input>(
    input: &'input ModulePlacementInput<'_>,
) -> JavaScriptModulePaths<'input> {
    let Some(metadata) = captured_metadata(input) else {
        return JavaScriptModulePaths::default();
    };
    let exports = if matches!(metadata.exports, Some(Exports::Subpaths(_))) {
        entry_modules(
            &PackageFiles::captured(input),
            &metadata,
            ShippedLanguage::JavaScript,
            true,
            &mut BTreeMap::new(),
            &mut builds::Walk::new(input),
        )
        .0
    } else {
        BTreeMap::new()
    };
    let commands = metadata.command_paths();
    let mut scopes = BTreeMap::new();
    for source in input.files().iter().chain(input.context_sources()) {
        let Some(directory) =
            manifest_directory(source.path().as_str()).filter(|directory| !directory.is_empty())
        else {
            continue;
        };
        let mode = (source.text().len() <= input.syntax().source_bytes_max())
            .then(|| serde_json::from_str::<internal_modules::NestedManifest>(source.text()).ok())
            .flatten()
            .filter(|manifest| {
                manifest
                    .name
                    .as_deref()
                    .is_none_or(|name| name == metadata.name)
            })
            .map(|manifest| manifest.module_type == Some(ModuleType::Module));
        scopes
            .entry(directory)
            .and_modify(|previous| *previous = None)
            .or_insert(mode);
    }
    let root = metadata.module_type == Some(ModuleType::Module);
    let mut paths = JavaScriptModulePaths::default();
    for source in input.files() {
        let path = source.path().as_str();
        let Some(
            extension @ (EcmaScriptExtension::Js
            | EcmaScriptExtension::Mjs
            | EcmaScriptExtension::Cjs),
        ) = path
            .rfind('.')
            .and_then(|dot| EcmaScriptExtension::parse(&path[dot..]))
        else {
            continue;
        };
        if extension == EcmaScriptExtension::Js && is_module_scope(path, root, &scopes) {
            paths.scopes.insert(path);
        } else if commands.contains(path)
            || exports
                .get(source.path())
                .and_then(Option::as_deref)
                .is_some_and(|module| module != metadata.name)
        {
            paths.routes.insert(path);
        }
    }
    paths
}

fn is_module_scope(path: &str, mut module: bool, scopes: &BTreeMap<&str, Option<bool>>) -> bool {
    for (end, _) in path.match_indices('/') {
        match scopes.get(&path[..end]) {
            Some(Some(nested)) => module = *nested,
            Some(None) => return false,
            None => {}
        }
    }
    module
}

/// The one manifest at the root of `input`, within the bound of a source.
fn root_manifest<'input>(input: &'input ModulePlacementInput<'_>) -> Option<&'input str> {
    let mut sources = input
        .files()
        .iter()
        .chain(input.context_sources())
        .filter(|source| source.path().as_str() == PACKAGE_MANIFEST);
    let source = sources.next()?;
    if source.text().len() > input.syntax().source_bytes_max() || sources.next().is_some() {
        return None;
    }
    Some(source.text())
}

fn captured_metadata(input: &ModulePlacementInput<'_>) -> Option<PackageMetadata> {
    let metadata = PackageMetadata::parse(root_manifest(input)?)?;
    let accepted = match input.namespace() {
        SymbolNamespace::Package { manager, name, .. } => {
            manager == "npm"
                && metadata.name == *name
                && input.release_version() == Some(metadata.version.as_str())
        }
        SymbolNamespace::Local
        | SymbolNamespace::NamedLocal { .. }
        | SymbolNamespace::ProfileLocal { .. }
        | SymbolNamespace::NamedProfileLocal { .. } => !metadata.name.is_empty(),
        SymbolNamespace::Runtime { .. } => false,
    };
    accepted.then_some(metadata)
}

fn entry_modules(
    files: &PackageFiles<'_>,
    metadata: &PackageMetadata,
    language: ShippedLanguage,
    has_files: bool,
    aliases: &mut BTreeMap<(ShippedLanguage, ProjectPath), Vec<String>>,
    walk: &mut builds::Walk<'_>,
) -> (BTreeMap<ProjectPath, Option<String>>, bool) {
    let declaration_root = (language == ShippedLanguage::TypeScript)
        .then(|| {
            metadata
                .exports
                .as_ref()?
                .target(language)?
                .strip_prefix("./")
        })
        .flatten()
        .filter(|path| export_subpath_is_valid(path))
        .and_then(|path| files.export_type_root(path));
    let Some(export_map @ Exports::Subpaths(exports)) = &metadata.exports else {
        let entry =
            declaration_root.map_or_else(|| entry::resolve(files, metadata, language), Entry::File);
        return match entry {
            Entry::File(path) => (BTreeMap::from([(path, Some(metadata.name.clone()))]), false),
            Entry::Unknown => (BTreeMap::new(), has_files),
            Entry::Absent => (BTreeMap::new(), false),
        };
    };
    let mut candidates = BTreeMap::<ProjectPath, Vec<EntryCandidate>>::new();
    let mut unresolved = false;
    for (key, target) in &exports.0 {
        if walk.step().is_none() {
            unresolved = true;
            break;
        }
        let (primary, choices) = target.publication_routes(language);
        if primary.is_none() {
            unresolved |= !target.excludes_all(language);
        }
        let types = language == ShippedLanguage::TypeScript;
        for choice in choices {
            let Some(entries) = route_candidates(
                files,
                export_map,
                &metadata.name,
                (key, target),
                language,
                choice,
                walk,
            ) else {
                unresolved |= primary == Some(choice);
                continue;
            };
            for (path, entry) in entries {
                if !types
                    || (!entry.inferred
                        && crate::static_resolution::is_declaration_file(path.as_str()))
                {
                    walk.record(&entry, path.clone());
                }
                if primary == Some(choice) {
                    candidates.entry(path).or_default().push(entry);
                }
            }
        }
    }
    let modules = candidates
        .into_iter()
        .map(|(path, candidates)| {
            let previous = shared_inferred(&candidates)
                .then(|| format!("{}/{}", metadata.name, path.as_str()));
            let (module, others) = file_module(candidates, previous);
            if !others.is_empty() {
                aliases.insert((language, path.clone()), others);
            }
            (path, module)
        })
        .collect();
    (modules, unresolved)
}

/// Expand one selected route once, sharing the resulting files between
/// declaration placement, aliases and build discovery.
fn route_candidates(
    files: &PackageFiles<'_>,
    exports: &Exports,
    name: &str,
    (key, target): (&str, &ExportTarget),
    language: ShippedLanguage,
    pattern: &str,
    walk: &mut builds::Walk<'_>,
) -> Option<BTreeMap<ProjectPath, EntryCandidate>> {
    if !key.contains('*') {
        let suffix = if key == "." {
            ""
        } else {
            export_subpath_is_valid(key.strip_prefix("./")?).then_some(&key[1..])?
        };
        let relative = pattern.strip_prefix("./")?;
        if !export_subpath_is_valid(relative) {
            return None;
        }
        let path = ProjectPath::new(relative).ok()?;
        let selected = entry_file(files, language, &path);
        let inferred = selected != path;
        return Some(BTreeMap::from([(
            selected,
            EntryCandidate {
                inferred,
                key: key.to_owned(),
                module: format!("{name}{suffix}"),
                unconditional: target.is_unconditional(language),
                pattern: false,
            },
        )]));
    }
    let (prefix, suffix) = key.split_once('*').filter(|(prefix, suffix)| {
        prefix.starts_with("./")
            && !suffix.contains('*')
            && export_subpath_is_valid(&key[2..].replace('*', "pattern"))
    })?;
    if !pattern.contains('*') {
        return None;
    }
    let mut candidates = BTreeMap::new();
    let captures = walk.captures(files, pattern, language)?;
    for matched in captures.iter().map(String::as_str) {
        walk.step()?;
        let subpath = format!("{prefix}{matched}{suffix}");
        if !export_subpath_is_valid(&subpath[2..]) {
            continue;
        }
        // Inverting a target only proposes a name. Resolve that name again so an
        // exact key, a more specific pattern or an exclusion can decide it.
        if !exports
            .subpath_claim(&subpath)
            .is_some_and(|(selected, capture)| {
                std::ptr::eq(selected, target) && capture == Some(matched)
            })
        {
            continue;
        }
        let runtime =
            expanded_pattern(pattern.strip_prefix("./")?, matched, PROJECT_PATH_BYTES_MAX)?;
        let runtime = ProjectPath::new(runtime).ok()?;
        let selected = entry_file(files, language, &runtime);
        let inferred = selected != runtime;
        candidates.insert(
            selected,
            EntryCandidate {
                inferred,
                module: format!("{name}{}", &subpath[1..]),
                key: subpath,
                unconditional: target.is_unconditional(language),
                pattern: true,
            },
        );
    }
    Some(candidates)
}

/// The longest expanded target that can name a file: a project path behind `./`.
const EXPANDED_TARGET_BYTES_MAX: usize = PROJECT_PATH_BYTES_MAX + "./".len();

/// `pattern` with `capture` in place of every star, or `None` when that is longer than
/// `bytes_max`. The length is known before the text is built.
fn expanded_pattern(pattern: &str, capture: &str, bytes_max: usize) -> Option<String> {
    let stars = pattern.bytes().filter(|byte| *byte == b'*').count();
    let bytes = capture
        .len()
        .checked_mul(stars)?
        .checked_add(pattern.len() - stars)?;
    (bytes <= bytes_max).then(|| pattern.replace('*', capture))
}

/// Every star in a Node target repeats the same subpath capture, including slashes.
fn target_pattern_match<'path>(pattern: &str, path: &'path str) -> Option<&'path str> {
    let (prefix, _) = pattern.split_once('*')?;
    let stars = pattern.bytes().filter(|byte| *byte == b'*').count();
    let captured_bytes = path.len().checked_sub(pattern.len() - stars)?;
    if captured_bytes == 0 || captured_bytes % stars != 0 {
        return None;
    }
    let matched = path.get(prefix.len()..prefix.len() + captured_bytes / stars)?;
    (pattern.replace('*', matched) == path).then_some(matched)
}

/// Substitution precedes the runtime file probe, including for declaration-only archives.
fn entry_file(
    files: &PackageFiles<'_>,
    language: ShippedLanguage,
    path: &ProjectPath,
) -> ProjectPath {
    if language == ShippedLanguage::TypeScript
        && let Some(file) = files.export_type_root(path.as_str())
    {
        return file;
    }
    path.clone()
}

/// Competing inferred routes previously left the declaration at its file address.
fn shared_inferred(entries: &[EntryCandidate]) -> bool {
    entries.len() > 1
        && entries
            .iter()
            .all(|route| route.inferred && route.key != ".")
        && (entries.iter().all(|route| route.pattern)
            || entries.iter().filter(|route| !route.pattern).count() > 1)
}

/// One subpath whose target is a file.
struct EntryCandidate {
    inferred: bool,
    key: String,
    module: String,
    unconditional: bool,
    pattern: bool,
}

/// Keep the established member address. Exact, explicit targets precede
/// inferred and expanded ones. An unconditional route already owning a file
/// takes precedence over a conditional root.
fn file_module(
    mut candidates: Vec<EntryCandidate>,
    previous: Option<String>,
) -> (Option<String>, Vec<String>) {
    candidates.sort_by(|left, right| {
        (
            left.inferred,
            left.pattern,
            !left.unconditional,
            left.key != ".",
            &left.key,
        )
            .cmp(&(
                right.inferred,
                right.pattern,
                !right.unconditional,
                right.key != ".",
                &right.key,
            ))
    });
    let mut names = candidates.into_iter().map(|candidate| candidate.module);
    let module = previous.or_else(|| names.next());
    let others = names.filter(|name| Some(name) != module.as_ref()).collect();
    (module, others)
}

/// The exported unit itself is the declaration shared by the module spellings.
/// Its members stay at the defining module and are never copied under the alias.
fn place_module_aliases(
    input: &ModulePlacementInput<'_>,
    file: &SelectedFile<'_>,
    names: Vec<String>,
    prepared: &mut PreparedModule,
) {
    let path = file.path.as_str();
    let Some(target) = prepared
        .anchors
        .get(path)
        .and_then(|anchors| anchors.get("."))
    else {
        return;
    };
    if file.source.is_empty() || file.syntax.has_errors() {
        prepared.unresolved_exports = true;
        return;
    }
    for name in names {
        let Ok(identity) = target.with_path(&SymbolPath::module_specifier(&name, Vec::new()))
        else {
            prepared.unresolved_exports = true;
            continue;
        };
        prepared.exports.push(ExportBinding {
            path: path.to_owned(),
            binding: SyntaxExportBinding {
                kind: SyntaxExportKind::Namespace,
                range: ByteRange {
                    start: 0,
                    end: file.source.len() as u64,
                },
                local: None,
                exported: None,
                source: None,
                container: None,
                type_only: false,
            },
            identity,
            target: target.clone(),
            target_owner: input.namespace().address_namespace(),
            target_path: path.to_owned(),
            target_ordinal: 0,
            target_qualified_name: ".".to_owned(),
            target_range: None,
            qualified_name: name.clone(),
            name,
        });
    }
}

/// A published package can reference its own exports under its checked manifest name.
pub(crate) fn has_self_reference(input: &ModulePlacementInput<'_>) -> bool {
    captured_metadata(input).is_some_and(|metadata| metadata.exports.is_some())
}

fn export_subpath_is_valid(path: &str) -> bool {
    !path.is_empty()
        && !path.chars().any(|character| {
            character.is_control() || matches!(character, '*' | '%' | '?' | '#' | '\\')
        })
        && path
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".." | "node_modules"))
}

fn entry_path(metadata: &PackageMetadata, language: ShippedLanguage) -> Option<ProjectPath> {
    let target = entry_target(metadata, language)?;
    let path = ProjectPath::new(target.strip_prefix("./").unwrap_or(target)).ok()?;
    (!path.as_str().is_empty()).then_some(path)
}

/// Associates explicit declared types with one captured defining export.
/// Callable facts establish category, not parameter or return equivalence.
/// Export conditions that name several implementation files associate none of them.
#[rift_tracing::timed("analysis.typescript_declared_types", component = "analysis")]
fn map_declared_types(
    files: &PackageFiles<'_>,
    metadata: &PackageMetadata,
    selected: &[SelectedFile<'_>],
    prepared: &mut PreparedModule,
) {
    if metadata
        .exports
        .as_ref()
        .is_some_and(Exports::has_several_implementations)
    {
        return;
    }
    // Two written implementations leave open which one the types describe.
    if matches!((metadata.main(), metadata.module.as_deref()), (Some(main), Some(module)) if main != module)
    {
        return;
    }
    let Entry::File(types_path) = entry::resolve(files, metadata, ShippedLanguage::TypeScript)
    else {
        return;
    };
    let Entry::File(implementation_path) =
        entry::resolve(files, metadata, ShippedLanguage::JavaScript)
    else {
        return;
    };
    if types_path == implementation_path {
        return;
    }
    let mut types = selected.iter().filter(|file| file.path == &types_path);
    let Some(types_file) = types.next() else {
        return;
    };
    let mut implementations = selected
        .iter()
        .filter(|file| file.path == &implementation_path);
    let Some(implementation) = implementations.next() else {
        return;
    };
    if types.next().is_some()
        || implementations.next().is_some()
        || !ShippedLanguage::of(types_file.syntax.language())
            .is_some_and(ShippedLanguage::is_typescript)
        || ShippedLanguage::of(implementation.syntax.language())
            != Some(ShippedLanguage::JavaScript)
        || !selected_source_is_valid(files, types_file)
        || !selected_source_is_valid(files, implementation)
    {
        return;
    }
    let Some(types_anchors) = prepared.anchors.get(types_path.as_str()) else {
        return;
    };
    let Some(implementation_anchors) = prepared.anchors.get(implementation_path.as_str()) else {
        return;
    };
    let mapped = map_files(
        types_file,
        implementation,
        types_anchors,
        implementation_anchors,
        None,
    );
    if !mapped.is_empty() {
        prepared
            .mappings
            .entry(types_path.as_str().to_owned())
            .or_default()
            .extend(mapped);
    }
}

fn map_files(
    types_file: &SelectedFile<'_>,
    implementation: &SelectedFile<'_>,
    types_anchors: &BTreeMap<String, SymbolAddress>,
    implementation_anchors: &BTreeMap<String, SymbolAddress>,
    container: Option<&str>,
) -> BTreeMap<String, LogicalDeclaration> {
    let types = named_export_targets_in(types_file, types_anchors, container);
    let implementations = named_export_targets(implementation, implementation_anchors);
    let mut mapped = BTreeMap::new();
    for (name, declared) in types {
        let (Some((declared, _)), Some(Some((target, identity)))) =
            (declared, implementations.get(&name))
        else {
            continue;
        };
        let declared_callable = declared.kinds.contains(&SymbolKind::Callable);
        let target_callable = target.kinds.contains(&SymbolKind::Callable);
        let category_matches = match (Kind::parse(declared.kind), Kind::parse(target.kind)) {
            (Some(Kind::Variable), Some(Kind::Variable)) => {
                declared.kinds.contains(&SymbolKind::Value)
                    && target.kinds.contains(&SymbolKind::Value)
                    && declared_callable == target_callable
            }
            (Some(Kind::Function | Kind::Variable), Some(Kind::Function)) => {
                declared_callable
                    && target_callable
                    && (Kind::Variable.matches(declared.kind) || !declared.signatures.is_empty())
                    && !target.signatures.is_empty()
            }
            _ => false,
        };
        if !category_matches || target.container.is_some() {
            continue;
        }
        let declared_identity = types_anchors.get(&declared.qualified_name);
        for symbol in types_file.syntax.symbols() {
            if symbol.container.as_deref() == container
                && symbol.name == declared.name
                && types_anchors.get(&symbol.qualified_name) == declared_identity
            {
                mapped.insert(
                    symbol.qualified_name.clone(),
                    LogicalDeclaration {
                        identity: (*identity).clone(),
                        language: implementation.syntax.language().clone(),
                    },
                );
            }
        }
    }
    mapped
}

type DeclarationTarget<'facts> = (&'facts SyntaxSymbol, &'facts SymbolAddress);

fn named_export_targets<'facts>(
    file: &'facts SelectedFile<'_>,
    anchors: &'facts BTreeMap<String, SymbolAddress>,
) -> BTreeMap<String, Option<DeclarationTarget<'facts>>> {
    named_export_targets_in(file, anchors, None)
}

fn named_export_targets_in<'facts>(
    file: &'facts SelectedFile<'_>,
    anchors: &'facts BTreeMap<String, SymbolAddress>,
    container: Option<&str>,
) -> BTreeMap<String, Option<DeclarationTarget<'facts>>> {
    let declarations = declaration_targets(file.syntax, anchors);
    let mut exports = BTreeMap::new();
    for binding in file.syntax.export_bindings().unwrap_or_default() {
        if binding.kind != SyntaxExportKind::Named
            || binding.source.is_some()
            || binding.container.as_deref() != container
        {
            continue;
        }
        let Some(local) = binding
            .local
            .and_then(|range| binding_name(file.source, range))
        else {
            continue;
        };
        let Some(name) = binding
            .exported
            .and_then(|range| binding_name(file.source, range))
        else {
            continue;
        };
        let target = declarations
            .get(&(container.map(str::to_owned), local))
            .copied()
            .flatten();
        match exports.entry(name) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(target);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if entry.get().map(|(_, identity)| identity) != target.map(|(_, identity)| identity)
                {
                    entry.insert(None);
                }
            }
        }
    }
    exports
}

fn entry_target(metadata: &PackageMetadata, language: ShippedLanguage) -> Option<&str> {
    if let Some(exports) = &metadata.exports {
        return exports.target(language);
    }
    if metadata.types_versions.is_some() {
        return None;
    }
    match language {
        ShippedLanguage::TypeScript => metadata.package_file(),
        ShippedLanguage::JavaScript => match (metadata.main(), metadata.module.as_deref()) {
            (Some(main), Some(module)) if main != module => None,
            (Some(main), _) => Some(main),
            (_, Some(module)) => Some(module),
            _ => None,
        },
        _ => None,
    }
}

/// The package manifest's module kind, decoded by every manifest reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(from = "serde_json::Value")]
pub(crate) enum ModuleType {
    Module,
    CommonJs,
    Other,
}

impl From<serde_json::Value> for ModuleType {
    fn from(value: serde_json::Value) -> Self {
        use rift_syntax::EcmaScriptWellKnownName;
        match value.as_str().and_then(EcmaScriptWellKnownName::parse) {
            Some(EcmaScriptWellKnownName::Module) => Self::Module,
            Some(EcmaScriptWellKnownName::Commonjs) => Self::CommonJs,
            _ => Self::Other,
        }
    }
}

#[derive(Deserialize)]
struct PackageMetadata {
    name: String,
    version: String,
    /// Kept as written: TypeScript reads a field that is no string as unset.
    types: Option<serde_json::Value>,
    typings: Option<serde_json::Value>,
    main: Option<CapturedMain>,
    module: Option<String>,
    exports: Option<Exports>,
    bin: Option<CapturedCommands>,
    imports: Option<CapturedPackageImports>,
    #[serde(rename = "typesVersions")]
    types_versions: Option<serde_json::Value>,
    #[serde(rename = "type")]
    module_type: Option<ModuleType>,
}

/// The private imports a manifest states. They hold for the files beside it, whether or not
/// the package has a name, a version or an entry.
#[derive(Deserialize)]
struct ImportingManifest {
    imports: Option<CapturedPackageImports>,
}

impl PackageMetadata {
    fn parse(source: &str) -> Option<Self> {
        let metadata: Self = serde_json::from_str(source).ok()?;
        match metadata.main {
            Some(CapturedMain::Disabled(disabled)) => (!disabled
                && matches!(metadata.exports, Some(Exports::Subpaths(_))))
            .then_some(metadata),
            _ => Some(metadata),
        }
    }

    fn package_loader(&self) -> Loader {
        if self.module_type == Some(ModuleType::Module) {
            Loader::Module
        } else {
            Loader::CommonJs
        }
    }

    /// The loaders of the package root's typesVersions redirects. In
    /// `loadNodeModuleFromDirectoryWorker` the redirect loader clears ESM mode only for a
    /// package that is not type module, so a module package keeps either importer mode.
    fn root_redirect_loaders(&self) -> &'static [Loader] {
        match self.package_loader() {
            Loader::Module => &[Loader::Module, Loader::CommonJs],
            Loader::CommonJs => &[Loader::CommonJs],
        }
    }

    fn main(&self) -> Option<&str> {
        match self.main.as_ref()? {
            CapturedMain::Path(path) => Some(path),
            CapturedMain::Disabled(_) => None,
        }
    }

    fn command_paths(&self) -> BTreeSet<String> {
        let mut paths = BTreeSet::new();
        let mut retain = |target: &str| {
            if let Some(path) = folder_path("", target).filter(|path| export_subpath_is_valid(path))
            {
                paths.insert(path);
            }
        };
        match &self.bin {
            Some(CapturedCommands::Path(path)) => retain(path),
            Some(CapturedCommands::Paths(commands)) => {
                for path in commands.values() {
                    retain(path);
                }
            }
            Some(CapturedCommands::Unresolved(_)) | None => {}
        }
        paths
    }
}

impl PackageFileFields for PackageMetadata {
    fn string(&self, field: PackageFileField) -> Option<&str> {
        match field {
            PackageFileField::Typings => self.typings.as_ref()?.as_str(),
            PackageFileField::Types => self.types.as_ref()?.as_str(),
            PackageFileField::Main => self.main(),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CapturedMain {
    Path(String),
    Disabled(bool),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum CapturedCommands {
    Path(String),
    Paths(BTreeMap<String, String>),
    Unresolved(de::IgnoredAny),
}

/// Import targets selected in the same declared condition order as package exports.
#[derive(Deserialize)]
#[serde(untagged)]
enum CapturedPackageImports {
    Routes(OrderedConditions),
    Unresolved(de::IgnoredAny),
}

/// Custom conditions are usable only when the importing program is known.
#[derive(Clone, Copy)]
pub(crate) enum ConfiguredConditions<'a> {
    Known(&'a [String]),
    Unknown(&'a [String]),
}

/// The ordered target of one manifest key, evaluated with the importing program's conditions.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
struct RouteTargets {
    target: Option<ExportTarget>,
    conditions: BTreeSet<String>,
}

impl RouteTargets {
    fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (names, tracker) = self.conditions.get_heap_size_with_tracker(tracker);
        let (target, tracker) = match &self.target {
            Some(target) => target.retained_size(tracker),
            None => (0, tracker),
        };
        (names.saturating_add(target), tracker)
    }

    fn of(target: &ExportTarget) -> Self {
        Self {
            target: Some(target.clone()),
            conditions: target.condition_names(),
        }
    }

    fn path(
        &self,
        reader: ModuleReader,
        added: ConfiguredConditions<'_>,
        runtime: bool,
    ) -> Option<&str> {
        let target = self.target.as_ref()?;
        let added = match added {
            ConfiguredConditions::Known(names) => names,
            ConfiguredConditions::Unknown(names) => {
                if names.iter().any(|name| self.conditions.contains(name)) {
                    return None;
                }
                &[]
            }
        };
        target
            .file_for(reader, added, runtime, TargetUse::File)
            .file()
    }
}

impl ExportTarget {
    /// Both publication and installed lookups match the loader's conditions in
    /// manifest order. Only identity evidence has a stricter array guard.
    fn file_for(
        &self,
        reader: ModuleReader,
        added: &[String],
        runtime: bool,
        use_target: TargetUse,
    ) -> SelectedTarget<'_> {
        let select = |types, standard: &[PackageCondition<'_>]| {
            let selected = standard
                .iter()
                .copied()
                .chain(added.iter().map(|name| PackageCondition::parse(name)))
                .collect::<Vec<_>>();
            self.select(types && !runtime, &selected, false, use_target)
        };
        match reader {
            ModuleReader::Node(loader) => select(
                false,
                consumer_conditions(ShippedLanguage::JavaScript, loader),
            ),
            ModuleReader::TypeScript(loader) => select(
                true,
                consumer_conditions(ShippedLanguage::TypeScript, loader),
            ),
            ModuleReader::Bundler(loader) => select(true, bundler_conditions(loader)),
            ModuleReader::Unstated(loader) => {
                let bundled = select(true, bundler_conditions(loader));
                let node = select(
                    true,
                    consumer_conditions(ShippedLanguage::TypeScript, loader),
                );
                if bundled.file() == node.file() {
                    bundled
                } else {
                    SelectedTarget::Refused
                }
            }
            ModuleReader::Folders => SelectedTarget::Unmatched,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct RoutePattern {
    prefix: String,
    suffix: String,
    targets: RouteTargets,
}

/// The `imports` or the `exports` of a package manifest by their keys. No route leaves the
/// package.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct PackageRoutes {
    exact: BTreeMap<String, RouteTargets>,
    patterns: Vec<RoutePattern>,
}

impl PackageRoutes {
    pub(crate) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (exact, tracker) =
            rift_protocol::retained_map_material(&self.exact, tracker, RouteTargets::retained_size);
        self.patterns.iter().fold(
            (
                exact.saturating_add(
                    self.patterns
                        .capacity()
                        .saturating_mul(std::mem::size_of::<RoutePattern>()),
                ),
                tracker,
            ),
            |(bytes, tracker), pattern| {
                let (prefix, tracker) = pattern.prefix.get_heap_size_with_tracker(tracker);
                let (suffix, tracker) = pattern.suffix.get_heap_size_with_tracker(tracker);
                let (target, tracker) = pattern.targets.retained_size(tracker);
                (
                    bytes
                        .saturating_add(prefix)
                        .saturating_add(suffix)
                        .saturating_add(target),
                    tracker,
                )
            },
        )
    }

    /// The private imports of the root manifest.
    pub(crate) fn captured(input: &ModulePlacementInput<'_>) -> Option<Self> {
        if input.namespace().is_local() {
            Self::stated_imports(root_manifest(input)?)
        } else {
            Self::imports(captured_metadata(input)?.imports?)
        }
    }

    /// The private imports the text of a manifest states.
    pub(crate) fn stated_imports(manifest: &str) -> Option<Self> {
        let manifest = serde_json::from_str::<ImportingManifest>(manifest).ok()?;
        Self::imports(manifest.imports?)
    }

    /// The exports the text of a manifest states. Exports that cannot be read name no file.
    pub(crate) fn stated_exports(manifest: &str) -> Self {
        #[derive(Deserialize)]
        struct ExportingManifest {
            exports: Exports,
        }

        match serde_json::from_str::<ExportingManifest>(manifest).map(|manifest| manifest.exports) {
            Ok(Exports::Direct(path)) => Self::of(
                vec![(PACKAGE_ROOT_KEY.to_owned(), ExportTarget::Direct(path))],
                PACKAGE_ROOT_KEY,
            ),
            Ok(Exports::Subpaths(routes)) => Self::of(routes.0, PACKAGE_ROOT_KEY),
            Err(_) => Self::default(),
        }
    }

    fn imports(imports: CapturedPackageImports) -> Option<Self> {
        match imports {
            CapturedPackageImports::Routes(routes) => {
                Some(Self::of(routes.0, PRIVATE_IMPORT_PREFIX))
            }
            CapturedPackageImports::Unresolved(_) => None,
        }
    }

    /// The routes whose keys start with `prefix`: `#` before a private import, and `.` before
    /// the subpath of an export or alone for the package itself.
    fn of(routes: Vec<(String, ExportTarget)>, prefix: &str) -> Self {
        let mut read = Self::default();
        for (key, target) in routes {
            let Some(name) = key.strip_prefix(prefix) else {
                continue;
            };
            let targets = RouteTargets::of(&target);
            let is_root = prefix == PACKAGE_ROOT_KEY && name.is_empty();
            let name = if prefix == PACKAGE_ROOT_KEY {
                name.strip_prefix('/').unwrap_or_default()
            } else {
                name
            };
            if let Some((before, suffix)) = name.split_once('*') {
                if !suffix.contains('*') && export_subpath_is_valid(&format!("{before}x{suffix}")) {
                    read.patterns.push(RoutePattern {
                        prefix: key[..key.len() - suffix.len() - "*".len()].to_owned(),
                        suffix: suffix.to_owned(),
                        targets,
                    });
                }
            } else if is_root || export_subpath_is_valid(name) {
                read.exact.insert(key, targets);
            }
        }
        read.patterns.sort_by_key(|pattern| {
            std::cmp::Reverse((
                pattern.prefix.len(),
                pattern.prefix.len() + pattern.suffix.len(),
            ))
        });
        read
    }

    /// One exact lookup and at most one pass over the ordered patterns.
    pub(crate) fn lookup_steps(&self) -> usize {
        self.patterns.len().saturating_add(1)
    }

    /// Whether the manifest spells this complete import specifier.
    pub(crate) fn has_exact(&self, specifier: &str) -> bool {
        self.exact.contains_key(specifier)
    }

    /// Whether the package itself is one file for every consumer that reads `exports`.
    pub(crate) fn has_unconditional_entry(&self) -> bool {
        let entry = self.exact.get(PACKAGE_ROOT_KEY);
        entry.is_some_and(|targets| targets.conditions.is_empty())
    }

    /// The file of a private import, in the folder of the manifest. `added` are the
    /// conditions the configuration of the reader adds.
    pub(crate) fn destination(
        &self,
        specifier: &str,
        reader: ModuleReader,
        added: ConfiguredConditions<'_>,
        mut charge: impl FnMut(),
    ) -> Option<ProjectPath> {
        export_subpath_is_valid(specifier.strip_prefix(PRIVATE_IMPORT_PREFIX)?).then(|| {
            self.route(specifier, reader, added, false, || {
                charge();
                Some(())
            })
        })?
    }

    /// The file an export gives `reader`, in the folder of the manifest. An empty `subpath`
    /// names the package itself.
    pub(crate) fn exported(
        &self,
        subpath: &str,
        reader: ModuleReader,
        added: ConfiguredConditions<'_>,
        mut charge: impl FnMut(),
    ) -> Option<ProjectPath> {
        self.select_export(subpath, reader, added, false, || {
            charge();
            Some(())
        })
    }

    /// The same loader and conditions, without TypeScript's declaration overlay.
    pub(crate) fn runtime_export(
        &self,
        subpath: &str,
        reader: ModuleReader,
        added: ConfiguredConditions<'_>,
        charge: impl FnMut() -> Option<()>,
    ) -> Option<ProjectPath> {
        self.select_export(subpath, reader, added, true, charge)
    }

    fn select_export(
        &self,
        subpath: &str,
        reader: ModuleReader,
        added: ConfiguredConditions<'_>,
        runtime: bool,
        charge: impl FnMut() -> Option<()>,
    ) -> Option<ProjectPath> {
        if subpath.is_empty() {
            return self.route(PACKAGE_ROOT_KEY, reader, added, runtime, charge);
        }
        export_subpath_is_valid(subpath).then(|| {
            self.route(
                &format!("{PACKAGE_ROOT_KEY}/{subpath}"),
                reader,
                added,
                runtime,
                charge,
            )
        })?
    }

    fn route(
        &self,
        key: &str,
        reader: ModuleReader,
        added: ConfiguredConditions<'_>,
        runtime: bool,
        mut charge: impl FnMut() -> Option<()>,
    ) -> Option<ProjectPath> {
        charge()?;
        let path = if let Some(targets) = self.exact.get(key) {
            targets.path(reader, added, runtime)?.to_owned()
        } else {
            let mut selected = None;
            for pattern in &self.patterns {
                charge()?;
                if let Some(matched) = key
                    .strip_prefix(&pattern.prefix)
                    .and_then(|suffix| suffix.strip_suffix(&pattern.suffix))
                    .filter(|matched| !matched.is_empty())
                {
                    let target = pattern.targets.path(reader, added, runtime)?;
                    selected = expanded_pattern(target, matched, EXPANDED_TARGET_BYTES_MAX);
                    break;
                }
            }
            selected?
        };
        let path = path.strip_prefix("./")?;
        export_subpath_is_valid(path)
            .then(|| ProjectPath::new(path).ok())
            .flatten()
    }
}

/// The character every private import starts with.
const PRIVATE_IMPORT_PREFIX: &str = "#";
/// The key of the package itself in `exports`, which starts the key of each subpath too.
const PACKAGE_ROOT_KEY: &str = ".";

#[derive(Deserialize)]
#[serde(untagged)]
enum CapturedExports {
    Direct(String),
    Entries(OrderedConditions),
    Alternatives(Vec<ExportTarget>),
}

#[derive(Deserialize)]
#[serde(from = "CapturedExports")]
enum Exports {
    Direct(String),
    Subpaths(OrderedConditions),
}

impl From<CapturedExports> for Exports {
    /// A map whose keys name no subpath holds the conditions of the package entry itself.
    fn from(captured: CapturedExports) -> Self {
        match captured {
            CapturedExports::Direct(path) => Self::Direct(path),
            CapturedExports::Entries(entries)
                if entries.0.iter().any(|(key, _)| key.starts_with('.')) =>
            {
                Self::Subpaths(entries)
            }
            CapturedExports::Entries(conditions) => Self::Subpaths(OrderedConditions(vec![(
                ".".to_owned(),
                ExportTarget::Conditions(conditions),
            )])),
            CapturedExports::Alternatives(alternatives) => {
                Self::Subpaths(OrderedConditions(vec![(
                    ".".to_owned(),
                    ExportTarget::Alternatives(alternatives),
                )]))
            }
        }
    }
}

impl Exports {
    /// Whether the subpath `./path` names anything but the file at `path` to a consumer of
    /// `language`. The exact key decides, else the pattern with the longest prefix, as Node
    /// matches them.
    fn spells_other_file(&self, path: &str, language: ShippedLanguage) -> bool {
        let spelled = format!("./{path}");
        let Some((claim, capture)) = self.subpath_claim(&spelled) else {
            return false;
        };
        // An excluded expansion keeps its private physical identity only when the
        // inverting pattern also wins the claim for that identity.
        if capture.is_some()
            && let Self::Subpaths(exports) = self
            && let Some((key, target)) = exports
                .0
                .iter()
                .find(|(_, target)| std::ptr::eq(target, claim))
            && let Some((prefix, suffix)) = key.split_once('*')
            && let Some(matched) = target
                .target(language)
                .and_then(|pattern| target_pattern_match(pattern, &spelled))
        {
            let subpath = format!("{prefix}{matched}{suffix}");
            if self
                .subpath_claim(&subpath)
                .is_some_and(|(selected, _)| selected.excludes_all(language))
            {
                return false;
            }
        }
        claim.names_other(&spelled, capture, language)
    }

    /// A direct runtime pattern may append a runtime extension to a physical declaration
    /// path. A relative module can keep its source identity when no recorded type of that
    /// expanded runtime path competes for it.
    fn permits_relative_declaration(&self, path: &str, files: &PackageFiles<'_>) -> bool {
        let spelled = format!("./{path}");
        let Some((ExportTarget::Direct(target), Some(matched))) = self.subpath_claim(&spelled)
        else {
            return false;
        };
        // The target names `path` with a runtime extension, so a much longer one does not.
        let bytes_max = spelled.len().saturating_add(PROJECT_PATH_BYTES_MAX);
        let Some(expanded) = expanded_pattern(target, matched, bytes_max) else {
            return false;
        };
        let Some(expanded) = expanded.strip_prefix("./") else {
            return false;
        };
        crate::static_resolution::declared_extensions(
            expanded,
            crate::static_resolution::Spelling::PackageTarget,
        )
        .is_some_and(|(stem, _, _)| stem == path && !files.has_type_substitution(expanded))
    }

    fn subpath_claim<'path>(
        &self,
        spelled: &'path str,
    ) -> Option<(&ExportTarget, Option<&'path str>)> {
        let Self::Subpaths(paths) = self else {
            return None;
        };
        if let Some((_, target)) = paths.0.iter().find(|(key, _)| key == spelled) {
            return Some((target, None));
        }
        paths
            .0
            .iter()
            .filter_map(|(key, target)| {
                let (prefix, suffix) = key.split_once('*')?;
                let matched = spelled.strip_prefix(prefix)?.strip_suffix(suffix)?;
                (!matched.is_empty()).then_some((prefix.len(), key.len(), matched, target))
            })
            .max_by_key(|(prefix, key, ..)| (*prefix, *key))
            .map(|(.., matched, target)| (target, Some(matched)))
    }

    fn target(&self, language: ShippedLanguage) -> Option<&str> {
        match self {
            Self::Direct(path) => Some(path),
            Self::Subpaths(_) => self.entry()?.target(language),
        }
    }

    fn entry(&self) -> Option<&ExportTarget> {
        let Self::Subpaths(paths) = self else {
            return None;
        };
        let (_, target) = paths.0.iter().find(|(key, _)| key == ".")?;
        Some(target)
    }

    /// Whether the conditions of the package entry name more than one file that is no
    /// declared type: which of them a declared type describes depends on the consumer.
    fn has_several_implementations(&self) -> bool {
        self.entry()
            .is_some_and(|target| target.implementations().len() > 1)
    }

    fn observed_targets(
        &self,
        name: &str,
        module: &str,
        conditions: &[&str],
    ) -> Option<(&str, &str)> {
        let key = if name == module {
            ".".to_owned()
        } else {
            let suffix = module.strip_prefix(name)?.strip_prefix('/')?;
            if !export_subpath_is_valid(suffix) {
                return None;
            }
            format!("./{suffix}")
        };
        match self {
            Self::Direct(path) if name == module => Some((path, path)),
            Self::Direct(_) => None,
            Self::Subpaths(paths) => {
                let target = &paths.0.iter().find(|(subpath, _)| subpath == &key)?.1;
                let conditions = conditions
                    .iter()
                    .map(|name| PackageCondition::parse(name))
                    .collect::<Vec<_>>();
                target
                    .selected_target(true, &conditions)
                    .zip(target.selected_target(false, &conditions))
            }
        }
    }
}

/// A condition name is either standard, compiler-version-qualified, or custom.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PackageCondition<'a> {
    Standard(EcmaScriptPackageCondition),
    VersionedTypes(&'a str),
    Custom(&'a str),
}

impl<'a> PackageCondition<'a> {
    fn parse(name: &'a str) -> Self {
        if let Some(version) = name.strip_prefix("types@") {
            Self::VersionedTypes(version)
        } else {
            EcmaScriptPackageCondition::parse(name).map_or(Self::Custom(name), Self::Standard)
        }
    }
}

/// How a static consumer loads a module. Node matches exactly one of `import` and `require`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, Deserialize,
)]
pub(crate) enum Loader {
    Module,
    CommonJs,
}

/// The conditions a consumer of `language` matches beside `types` and `default`. Custom,
/// community and bundler conditions match none: no static consumer enables them.
fn consumer_conditions(
    language: ShippedLanguage,
    loader: Loader,
) -> &'static [PackageCondition<'static>] {
    use EcmaScriptPackageCondition::{Import, ModuleSync, Node, Require};
    use PackageCondition::Standard;
    match (language, loader) {
        (ShippedLanguage::TypeScript, Loader::Module) => &[Standard(Node), Standard(Import)],
        (ShippedLanguage::TypeScript, Loader::CommonJs) => &[Standard(Node), Standard(Require)],
        (_, Loader::Module) => &[Standard(Node), Standard(Import), Standard(ModuleSync)],
        (_, Loader::CommonJs) => &[Standard(Node), Standard(Require), Standard(ModuleSync)],
    }
}

/// The conditions TypeScript matches beside `types` and `default` where it looks for packages
/// as a bundler does.
fn bundler_conditions(loader: Loader) -> &'static [PackageCondition<'static>] {
    use EcmaScriptPackageCondition::{Import, Require};
    use PackageCondition::Standard;
    match loader {
        Loader::Module => &[Standard(Import)],
        Loader::CommonJs => &[Standard(Require)],
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(untagged)]
enum ExportTarget {
    Direct(String),
    Conditions(OrderedConditions),
    Alternatives(Vec<ExportTarget>),
    Unresolved(UnresolvedTarget),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(from = "Option<Vec<de::IgnoredAny>>")]
enum UnresolvedTarget {
    /// `null`, which excludes the subpath for the conditions it is written under.
    Excluded,
    /// A target list with an unsupported element.
    List,
}

impl From<Option<Vec<de::IgnoredAny>>> for UnresolvedTarget {
    fn from(captured: Option<Vec<de::IgnoredAny>>) -> Self {
        match captured {
            None => Self::Excluded,
            Some(_) => Self::List,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TargetUse {
    Identity,
    File,
}

impl<'a> SelectedTarget<'a> {
    fn file(&self) -> Option<&'a str> {
        match self {
            Self::Path { path, .. } => Some(*path),
            _ => None,
        }
    }
}

/// What one export target gives a consumer.
enum SelectedTarget<'metadata> {
    Path {
        path: &'metadata str,
        declared: bool,
    },
    /// The written target gives this consumer no file.
    Excluded,
    /// Which file the written target gives this consumer is not established.
    Refused,
    /// The earlier array choice is unresolved even if another loader could select a file.
    RefusedAlternative,
    /// No condition of the consumer is written: a later condition can still match.
    Unmatched,
}

impl ExportTarget {
    fn retained_size<T: get_size2::GetSizeTracker>(&self, mut tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let mut bytes = 0_usize;
        let mut pending = vec![self];
        while let Some(target) = pending.pop() {
            match target {
                Self::Direct(path) => {
                    let (size, next) = path.get_heap_size_with_tracker(tracker);
                    bytes = bytes.saturating_add(size);
                    tracker = next;
                }
                Self::Conditions(conditions) => {
                    bytes = bytes.saturating_add(
                        conditions
                            .0
                            .capacity()
                            .saturating_mul(std::mem::size_of::<(String, ExportTarget)>()),
                    );
                    for (name, target) in &conditions.0 {
                        let (size, next) = name.get_heap_size_with_tracker(tracker);
                        bytes = bytes.saturating_add(size);
                        tracker = next;
                        pending.push(target);
                    }
                }
                Self::Alternatives(targets) => {
                    bytes = bytes.saturating_add(
                        targets
                            .capacity()
                            .saturating_mul(std::mem::size_of::<ExportTarget>()),
                    );
                    pending.extend(targets);
                }
                Self::Unresolved(_) => {}
            }
        }
        (bytes, tracker)
    }

    /// The target that holds the module identity for `language`: the one an ECMAScript
    /// module consumer selects in the declared order, else the one a `require` selects.
    fn target(&self, language: ShippedLanguage) -> Option<&str> {
        self.publication_routes(language).0
    }

    /// Keep all selected files for build discovery, even when a different
    /// loader owns the public module. A refused array cannot establish a holder.
    fn publication_routes(&self, language: ShippedLanguage) -> (Option<&str>, BTreeSet<&str>) {
        let mut choices = BTreeSet::new();
        let mut primary = None;
        let mut refused = false;
        for loader in [Loader::Module, Loader::CommonJs] {
            let reader = if language == ShippedLanguage::TypeScript {
                ModuleReader::TypeScript(loader)
            } else {
                ModuleReader::Node(loader)
            };
            match self.file_for(reader, &[], false, TargetUse::Identity) {
                SelectedTarget::Path { path, .. } => {
                    choices.insert(path);
                    if !refused {
                        primary.get_or_insert(path);
                    }
                }
                answer => {
                    refused |= matches!(answer, SelectedTarget::RefusedAlternative);
                    if matches!(
                        answer,
                        SelectedTarget::RefusedAlternative | SelectedTarget::Excluded
                    ) {
                        choices.extend(self.file_for(reader, &[], false, TargetUse::File).file());
                    }
                }
            }
        }
        (primary, choices)
    }

    /// Every static loader must exclude this key. TypeScript falls through null
    /// branches, so every reachable branch must exclude it too.
    fn excludes_all(&self, language: ShippedLanguage) -> bool {
        [Loader::Module, Loader::CommonJs]
            .into_iter()
            .all(|loader| {
                let conditions = consumer_conditions(language, loader);
                if language == ShippedLanguage::TypeScript {
                    self.typescript_excludes_all(conditions)
                } else {
                    matches!(self.node_target(conditions), SelectedTarget::Excluded)
                }
            })
    }

    /// Node skips null and unmatched array elements, but a matched null condition
    /// decides its object. Keep this separate from conservative identity selection.
    fn node_target(&self, selected: &[PackageCondition<'_>]) -> SelectedTarget<'_> {
        match self {
            Self::Direct(path) => SelectedTarget::Path {
                path,
                declared: false,
            },
            Self::Unresolved(UnresolvedTarget::Excluded) => SelectedTarget::Excluded,
            Self::Unresolved(UnresolvedTarget::List) => SelectedTarget::Refused,
            Self::Alternatives(targets) => {
                if targets.is_empty() {
                    return SelectedTarget::Excluded;
                }
                let mut result = SelectedTarget::Unmatched;
                for target in targets {
                    match target.node_target(selected) {
                        SelectedTarget::Excluded => result = SelectedTarget::Excluded,
                        SelectedTarget::Unmatched => {}
                        found => return found,
                    }
                }
                result
            }
            Self::Conditions(conditions) => {
                for (name, target) in &conditions.0 {
                    let condition = PackageCondition::parse(name);
                    if condition == PackageCondition::Standard(EcmaScriptPackageCondition::Default)
                        || selected.contains(&condition)
                    {
                        match target.node_target(selected) {
                            SelectedTarget::Unmatched => {}
                            found => return found,
                        }
                    }
                }
                SelectedTarget::Unmatched
            }
        }
    }

    fn typescript_excludes_all(&self, selected: &[PackageCondition<'_>]) -> bool {
        match self {
            Self::Unresolved(UnresolvedTarget::Excluded) => true,
            Self::Direct(_) | Self::Unresolved(UnresolvedTarget::List) => false,
            Self::Alternatives(targets) => targets
                .iter()
                .all(|target| target.typescript_excludes_all(selected)),
            Self::Conditions(conditions) => {
                let mut matched = false;
                for (name, target) in &conditions.0 {
                    let condition = PackageCondition::parse(name);
                    if matches!(condition, PackageCondition::VersionedTypes(_)) {
                        return false;
                    }
                    if matches!(
                        condition,
                        PackageCondition::Standard(
                            EcmaScriptPackageCondition::Default | EcmaScriptPackageCondition::Types
                        )
                    ) || selected.contains(&condition)
                    {
                        matched = true;
                        if !target.typescript_excludes_all(selected) {
                            return false;
                        }
                    }
                }
                matched
            }
        }
    }

    /// Whether the target was resolved by its first condition alone: a direct file, a first
    /// `default`, or a first `types` for TypeScript. A subpath that first resolves through
    /// the condition walk never takes a file from such a subpath.
    fn is_unconditional(&self, language: ShippedLanguage) -> bool {
        match self {
            Self::Direct(_) => true,
            Self::Unresolved(_) => false,
            Self::Alternatives(targets) => targets
                .first()
                .is_some_and(|target| target.is_unconditional(language)),
            Self::Conditions(conditions) => {
                conditions.0.first().is_some_and(|(condition, target)| {
                    let condition = PackageCondition::parse(condition);
                    (condition == PackageCondition::Standard(EcmaScriptPackageCondition::Default)
                        || (condition
                            == PackageCondition::Standard(EcmaScriptPackageCondition::Types)
                            && language == ShippedLanguage::TypeScript))
                        && target.is_unconditional(language)
                })
            }
        }
    }

    /// Whether the target gives a consumer of `language` anything but `file`, with `matched`
    /// in place of `*`. Conditions no static consumer enables count when it enables none.
    fn names_other(&self, file: &str, matched: Option<&str>, language: ShippedLanguage) -> bool {
        let is_file = |path: &str| match matched {
            Some(matched) => {
                expanded_pattern(path, matched, file.len()).is_some_and(|expanded| expanded == file)
            }
            None => path == file,
        };
        let mut unmatched = true;
        for loader in [Loader::Module, Loader::CommonJs] {
            let conditions = consumer_conditions(language, loader);
            match self.select(
                language == ShippedLanguage::TypeScript,
                conditions,
                false,
                TargetUse::Identity,
            ) {
                SelectedTarget::Unmatched => continue,
                SelectedTarget::Excluded => {}
                SelectedTarget::Path { path, .. } if is_file(path) => {}
                SelectedTarget::Path { .. }
                | SelectedTarget::Refused
                | SelectedTarget::RefusedAlternative => return true,
            }
            unmatched = false;
        }
        let mut pending = vec![self];
        while let Some(target) = pending.pop().filter(|_| unmatched) {
            match target {
                Self::Direct(path) if is_file(path) => {}
                Self::Unresolved(UnresolvedTarget::Excluded) => {}
                Self::Direct(_) | Self::Unresolved(UnresolvedTarget::List) => return true,
                Self::Alternatives(targets) => pending.extend(targets),
                Self::Conditions(conditions) => {
                    pending.extend(conditions.0.iter().map(|(_, target)| target));
                }
            }
        }
        false
    }

    /// Every condition written in the target.
    fn condition_names(&self) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        let mut pending = vec![self];
        while let Some(target) = pending.pop() {
            match target {
                Self::Direct(_) | Self::Unresolved(_) => {}
                Self::Alternatives(targets) => pending.extend(targets),
                Self::Conditions(conditions) => {
                    for (name, target) in &conditions.0 {
                        names.insert(name.clone());
                        pending.push(target);
                    }
                }
            }
        }
        names
    }

    fn selected_target(&self, types: bool, selected: &[PackageCondition<'_>]) -> Option<&str> {
        match self.select(types, selected, false, TargetUse::Identity) {
            SelectedTarget::Path { path, .. } => Some(path),
            SelectedTarget::Excluded
            | SelectedTarget::Refused
            | SelectedTarget::RefusedAlternative
            | SelectedTarget::Unmatched => None,
        }
    }

    /// The JSON reader that captured the metadata refuses nesting past its recursion limit.
    fn select(
        &self,
        types: bool,
        selected: &[PackageCondition<'_>],
        declared: bool,
        use_target: TargetUse,
    ) -> SelectedTarget<'_> {
        let conditions = match self {
            Self::Direct(path) => return SelectedTarget::Path { path, declared },
            Self::Unresolved(UnresolvedTarget::Excluded) => return SelectedTarget::Excluded,
            Self::Unresolved(UnresolvedTarget::List) => return SelectedTarget::Refused,
            Self::Alternatives(targets) => {
                return Self::select_alternative(targets, types, selected, declared, use_target);
            }
            Self::Conditions(conditions) => conditions,
        };
        for (name, target) in &conditions.0 {
            // A compiler version decides this selector, and no version is captured.
            let condition = PackageCondition::parse(name);
            if matches!(condition, PackageCondition::VersionedTypes(_)) {
                if types {
                    return SelectedTarget::Refused;
                }
                continue;
            }
            if condition != PackageCondition::Standard(EcmaScriptPackageCondition::Default)
                && !(types
                    && condition == PackageCondition::Standard(EcmaScriptPackageCondition::Types))
                && !selected.contains(&condition)
            {
                continue;
            }
            match target.select(
                types,
                selected,
                declared
                    || condition == PackageCondition::Standard(EcmaScriptPackageCondition::Types),
                use_target,
            ) {
                SelectedTarget::Unmatched => {}
                found => return found,
            }
        }
        SelectedTarget::Unmatched
    }

    /// Use an exact declaration target selected under a written `types` condition.
    /// A runtime path can redirect to types through extension substitution, which this
    /// metadata walk does not prove.
    /// Identity selection only lets a nonmatching condition advance to the next member;
    /// `node_target` separately checks whether later members prevent exclusion.
    fn select_alternative<'metadata>(
        targets: &'metadata [Self],
        types: bool,
        selected: &[PackageCondition<'_>],
        declared: bool,
        use_target: TargetUse,
    ) -> SelectedTarget<'metadata> {
        if targets.is_empty() {
            return SelectedTarget::Excluded;
        }
        for target in targets {
            match target.select(types, selected, declared, use_target) {
                SelectedTarget::Unmatched => {}
                SelectedTarget::Excluded if use_target == TargetUse::File => {}
                SelectedTarget::Refused => return SelectedTarget::RefusedAlternative,
                SelectedTarget::Path { path, declared } => {
                    let Some(relative) = path.strip_prefix("./") else {
                        if use_target == TargetUse::File {
                            continue;
                        }
                        return SelectedTarget::RefusedAlternative;
                    };
                    if !export_subpath_is_valid(&relative.replace('*', "pattern"))
                        || relative
                            .split('/')
                            .any(|part| part.eq_ignore_ascii_case("node_modules"))
                        || (use_target == TargetUse::Identity
                            && types
                            && (!declared
                                || !crate::static_resolution::is_declaration_file(relative)))
                    {
                        if use_target == TargetUse::File {
                            continue;
                        }
                        return SelectedTarget::RefusedAlternative;
                    }
                    return SelectedTarget::Path { path, declared };
                }
                found => return found,
            }
        }
        SelectedTarget::Unmatched
    }

    /// Every file written outside a declared types condition.
    fn implementations(&self) -> BTreeSet<&str> {
        let mut paths = BTreeSet::new();
        let mut pending = vec![self];
        while let Some(target) = pending.pop() {
            match target {
                Self::Direct(path) => {
                    paths.insert(path.as_str());
                }
                Self::Conditions(conditions) => pending.extend(
                    conditions
                        .0
                        .iter()
                        .filter(|(name, _)| {
                            PackageCondition::parse(name)
                                != PackageCondition::Standard(EcmaScriptPackageCondition::Types)
                        })
                        .map(|(_, target)| target),
                ),
                Self::Alternatives(targets) => pending.extend(targets),
                Self::Unresolved(_) => {}
            }
        }
        paths
    }
}

/// JSON condition order decides which target applies; retain the order from serde's map reader.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct OrderedConditions(Vec<(String, ExportTarget)>);

impl<'de> Deserialize<'de> for OrderedConditions {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ConditionsVisitor;
        impl<'de> de::Visitor<'de> for ConditionsVisitor {
            type Value = OrderedConditions;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("package export conditions")
            }
            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut conditions = Vec::new();
                let mut names = BTreeSet::new();
                while let Some((name, value)) = map.next_entry::<String, ExportTarget>()? {
                    if !names.insert(name.clone()) {
                        return Err(de::Error::custom("duplicate package export condition"));
                    }
                    conditions.push((name, value));
                }
                Ok(OrderedConditions(conditions))
            }
        }
        deserializer.deserialize_map(ConditionsVisitor)
    }
}

fn declaration_anchors(
    input: &ModulePlacementInput<'_>,
    file: &SelectedFile<'_>,
    module: Option<&str>,
) -> BTreeMap<String, SymbolAddress> {
    declaration_anchors_with_public(input, file, module, &BTreeSet::new())
}

fn declaration_anchors_with_public(
    input: &ModulePlacementInput<'_>,
    file: &SelectedFile<'_>,
    module: Option<&str>,
    public: &BTreeSet<String>,
) -> BTreeMap<String, SymbolAddress> {
    declaration_anchors_in(input, file, module, public, &BTreeMap::new())
}

/// Whether [`declaration_anchors`] gives the names of `now` the addresses it gave those of
/// `held`, for one path and owner: both declare the same names in the same order.
///
/// The address of a name follows from the names around it. Only an assignment and an ambient
/// module are read from their places or from the text as well, and in a file with a syntax
/// error the places decide which declarations are valid. This answers `false` for them.
pub(crate) fn declares_the_same_names(held: &SyntaxFacts, now: &SyntaxFacts) -> bool {
    let reads_its_place = |symbol: &SyntaxSymbol| {
        symbol.syntax_element_kind.is_some_and(|kind| {
            EcmaScriptNodeKind::AssignmentExpression.matches(kind)
                || EcmaScriptNodeKind::Module.matches(kind)
        })
    };
    held.language() == now.language()
        && !held.has_errors()
        && !now.has_errors()
        && held.symbols().len() == now.symbols().len()
        && held.symbols().iter().zip(now.symbols()).all(|(held, now)| {
            held.kind == now.kind
                && held.syntax_element_kind == now.syntax_element_kind
                && held.name == now.name
                && held.qualified_name == now.qualified_name
                && held.container == now.container
                && !reads_its_place(now)
        })
}

/// The same, with the module each relative augmentation of the file resolves to, by the
/// augmentation's qualified name. An unresolved relative augmentation takes no identity.
fn declaration_anchors_in(
    input: &ModulePlacementInput<'_>,
    file: &SelectedFile<'_>,
    module: Option<&str>,
    public: &BTreeSet<String>,
    augmentations: &BTreeMap<String, SymbolPath>,
) -> BTreeMap<String, SymbolAddress> {
    let syntax = file.syntax;
    let source = file.source;
    let module = module.map(|name| SymbolPath::module_specifier(name, Vec::new()));
    let mut paths = module_scope_paths(input, syntax, module.as_ref());
    let mut anchors = BTreeMap::new();
    let conflicts = assignment_name_conflicts(syntax, source);
    let assignments = syntax
        .export_bindings()
        .unwrap_or_default()
        .iter()
        .filter(|binding| binding.source.is_none())
        .filter_map(|binding| Some((binding.range, binding.local?, binding.container.as_deref())))
        .collect::<BTreeSet<_>>();
    let mut declarations = syntax
        .symbols()
        .iter()
        .filter(|symbol| {
            symbol.syntax_element_kind != Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
                || member_assignment(symbol)
                || symbol.kinds.contains(&SymbolKind::Public)
                || public.contains(&symbol.qualified_name)
                || symbol.name_range.is_some_and(|name| {
                    assignments.contains(&(symbol.item_range, name, export_container(symbol)))
                })
        })
        .collect::<Vec<_>>();
    // A checked out-of-line member may precede its hoisted constructor in source.
    // Process containing declarations first without changing the document's source order.
    declarations.sort_by_key(|symbol| symbol.qualified_name.len());
    for symbol in declarations {
        if symbol.is_ecmascript_package_binding()
            && (input.release_version().is_none()
                || !matches!(
                    input.namespace(),
                    rift_protocol::identity::SymbolNamespace::Package { .. }
                ))
        {
            continue;
        }
        if conflicting_assignment_name(&symbol.qualified_name, &conflicts) {
            continue;
        }
        let literal = match declared_module_name(symbol, source) {
            Some(name) if is_relative_module_name(&name) => {
                let Some(path) = augmentations.get(&symbol.qualified_name) else {
                    continue;
                };
                Some(path.clone())
            }
            Some(name) => Some(SymbolPath::module_specifier(&name, Vec::new())),
            None => None,
        };
        let declares_module = literal.is_some();
        let scope = supplemental_scope(symbol);
        let Some(mut path) = literal.or_else(|| {
            match &symbol.container {
                Some(container) => paths.get(container),
                None => module.as_ref(),
            }
            .cloned()
        }) else {
            continue;
        };
        if let Some(scope) = scope {
            path = path.child(scope.to_owned());
        } else if symbol.qualified_name != defining_name(symbol) {
            continue;
        }
        if !declares_module {
            path = path.child(symbol.name.clone());
        }
        let Ok(identity) = crate::PackageAnalyzer::symbol_address(
            &(input.namespace().clone()),
            syntax.language(),
            &path,
        ) else {
            continue;
        };
        paths.insert(symbol.qualified_name.clone(), path);
        anchors.insert(symbol.qualified_name.clone(), identity);
    }
    let mut anchors = super::retain_valid_declarations(input, file, anchors);
    if input.namespace().is_local() && module.is_some() {
        report_unaddressed_members(file, &anchors);
    }
    if let Some(module) = module
        && let Ok(identity) = crate::PackageAnalyzer::symbol_address(
            &(input.namespace().clone()),
            syntax.language(),
            &module,
        )
    {
        anchors.insert(".".to_owned(), identity);
    }
    anchors
}

fn report_unaddressed_members(file: &SelectedFile<'_>, anchors: &BTreeMap<String, SymbolAddress>) {
    for symbol in file.syntax.symbols() {
        if matches!(
            Kind::parse(symbol.kind),
            Some(Kind::Property | Kind::Method | Kind::Field | Kind::EnumMember)
        ) && !anchors.contains_key(&symbol.qualified_name)
        {
            rift_tracing::debug!(
                component = "analysis",
                operation = "analysis.typescript_member",
                path = file.path.as_str(),
                name = symbol.qualified_name.as_str(),
                start = symbol.item_range.start,
                "Member has no address"
            );
        }
    }
}

/// The paths a module has before its declarations are read, by the qualified name that a
/// declaration below them states as its container.
fn module_scope_paths(
    input: &ModulePlacementInput<'_>,
    syntax: &SyntaxFacts,
    module: Option<&SymbolPath>,
) -> BTreeMap<String, SymbolPath> {
    let mut paths = BTreeMap::<String, SymbolPath>::new();
    if let Some(module) = module {
        // An export assignment whose name a module-scope declaration takes is declared
        // under `exports`, the module's own object.
        paths.insert(
            EXPORTS_NAME.to_owned(),
            module.clone().child(EXPORTS_NAME.to_owned()),
        );
        // In a project's own files, what `declare global` adds stands below the module that
        // writes it. Several modules can add to one interface, each at its own address.
        if input.namespace().is_local()
            && ShippedLanguage::of(syntax.language()).is_some_and(ShippedLanguage::is_typescript)
        {
            let global = rift_syntax::EcmaScriptWellKnownName::Global.as_str();
            paths.insert(global.to_owned(), module.clone().child(global.to_owned()));
        }
    }
    paths
}

fn assignment_name_conflicts<'source>(
    syntax: &'source SyntaxFacts,
    source: &str,
) -> BTreeSet<&'source str> {
    let lexical = syntax
        .symbols()
        .iter()
        .filter(|symbol| {
            symbol.syntax_element_kind != Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
        })
        .map(|symbol| symbol.qualified_name.as_str())
        .collect::<BTreeSet<_>>();
    // A member assigned to a class or a constructor function is another contribution of a
    // same-named member (D38), never a conflict.
    let assignments = syntax
        .symbols()
        .iter()
        .filter(|symbol| {
            symbol.syntax_element_kind == Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
                && !member_assignment(symbol)
        })
        .map(|symbol| symbol.qualified_name.as_str())
        .filter(|name| lexical.contains(name))
        .collect::<BTreeSet<_>>();
    let literal = syntax
        .symbols()
        .iter()
        .filter(|symbol| {
            symbol.syntax_element_kind == Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
        })
        .filter(|symbol| assignment_name_is_literal(symbol, source))
        .map(|symbol| symbol.qualified_name.as_str())
        .collect::<BTreeSet<_>>();
    let generated = syntax
        .symbols()
        .iter()
        .filter(|symbol| {
            symbol.syntax_element_kind == Some(EcmaScriptNodeKind::AssignmentExpression.as_str())
        })
        .filter(|symbol| !assignment_name_is_literal(symbol, source))
        .map(|symbol| symbol.qualified_name.as_str());
    assignments
        .into_iter()
        .chain(generated.filter(|name| literal.contains(name)))
        .collect()
}

/// Whether an assignment declares a member of the declaration it belongs to: a method
/// or a field assigned to a class, a constructor function or its prototype.
fn member_assignment(symbol: &SyntaxSymbol) -> bool {
    matches!(
        Kind::parse(symbol.kind),
        Some(Kind::Method | Kind::Property)
    ) && symbol.container.is_some()
}

fn assignment_name_is_literal(symbol: &SyntaxSymbol, source: &str) -> bool {
    let Some(range) = symbol.name_range else {
        return false;
    };
    let (Ok(start), Ok(end)) = (usize::try_from(range.start), usize::try_from(range.end)) else {
        return false;
    };
    source.get(start..end) == Some(symbol.name.as_str())
}

fn conflicting_assignment_name(mut name: &str, conflicts: &BTreeSet<&str>) -> bool {
    // Each step removes a segment from the qualified name.
    loop {
        if conflicts.contains(name) {
            return true;
        }
        let Some((parent, _)) = name.rsplit_once('.') else {
            return false;
        };
        name = parent;
    }
}

fn supplemental_scope(symbol: &SyntaxSymbol) -> Option<&str> {
    if let Some(scope) = symbol.ecmascript_literal_scope() {
        return Some(scope);
    }
    let name = if (symbol.is_ecmascript_callback_parameter()
        || symbol.is_javascript_callback_pattern_parameter())
        && symbol.container.is_none()
    {
        symbol.qualified_name.as_str()
    } else if symbol.is_ecmascript_overload_parameter()
        || symbol.is_javascript_shorthand_parameter()
        || symbol.is_typescript_callable_type_parameter()
        || symbol.is_typescript_signature_type_parameter()
        || symbol.is_typescript_declared_signature_type_parameter()
        || symbol.is_typescript_inference_parameter()
        || symbol.is_typescript_mapped_type_parameter()
        || symbol.is_typescript_index_signature_parameter()
    {
        symbol
            .qualified_name
            .strip_prefix(symbol.container.as_deref()?)?
            .strip_prefix('.')?
    } else {
        return None;
    };
    let (scope, name) = name.split_once('.')?;
    (name == symbol.name).then_some(scope)
}

fn defining_name(symbol: &SyntaxSymbol) -> String {
    rift_syntax::ecmascript_qualified_name(
        symbol.container.as_deref().unwrap_or_default(),
        &symbol.name,
    )
}

/// The name of a top-level ambient module, `declare module "m"`, read from the string
/// literal its declaration names. As TypeScript's `isAmbientModule` does, the kind of the
/// `name` node decides, whatever comment precedes the declaration.
pub(crate) fn declared_module_name(symbol: &SyntaxSymbol, source: &str) -> Option<String> {
    if !Kind::Namespace.matches(symbol.kind)
        || symbol.container.is_some()
        || !symbol
            .syntax_element_kind
            .is_some_and(|kind| EcmaScriptNodeKind::Module.matches(kind))
    {
        return None;
    }
    observations::literal_module_name(source, symbol.name_range?)
}

/// The container the syntax provider gives an export assignment that shares its name with
/// a declaration of the module.
const EXPORTS_NAME: &str = rift_syntax::EcmaScriptWellKnownName::Exports.as_str();

/// The container of an export the symbol declares: `exports` is the module itself.
fn export_container(symbol: &SyntaxSymbol) -> Option<&str> {
    symbol
        .container
        .as_deref()
        .filter(|container| *container != EXPORTS_NAME)
}

/// Whether an ECMAScript specifier is relative to the importing file.
pub(crate) fn relative_specifier(specifier: &str) -> bool {
    matches!(specifier, "." | "..") || specifier.starts_with("./") || specifier.starts_with("../")
}

#[cfg(test)]
mod tests;
