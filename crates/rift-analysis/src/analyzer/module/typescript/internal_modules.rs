//! Modules of npm package files that no entry names.

use super::entry::{Entry, PackageFiles};
use super::{
    BTreeMap, BTreeSet, Exports, Loader, ModulePlacementInput, PackageMetadata, PreparedModule,
    ProjectPath, SelectedFile, SymbolAddress, SymbolNamespace, binding_name, declaration_anchors,
    module_language, observations, prepare_anchors, selected_source_is_valid,
};
use crate::static_resolution::is_declaration_file;
use rift_protocol::language::ShippedLanguage;
use rift_syntax::EcmaScriptDirective;
use rift_syntax::EcmaScriptExtension;
use rift_syntax::ScopedIdentityAnchors;
use serde::Deserialize;

pub(super) mod private_imports;
mod scopes;
pub(super) use scopes::{class_member_identities, private_local_identities};

/// Names every remaining selected source by its package-relative path.
///
/// An entry or observed file keeps its module. A nested package can supply files reached
/// through an exact private import. A path that another file's module or an `exports`
/// subpath spells stays with that one.
/// With an `exports` map no consumer reaches these files by path, so their declarations are
/// public only through an alias of a file that a consumer reaches. A name the file declares
/// in more than one scope takes no identity, since one path would name distinct declarations.
pub(super) fn prepare(
    input: &ModulePlacementInput<'_>,
    files: &PackageFiles<'_>,
    metadata: &PackageMetadata,
    entries: &BTreeSet<(ShippedLanguage, ProjectPath)>,
    selected: &[SelectedFile<'_>],
    prepared: &mut PreparedModule,
) {
    if !matches!(input.namespace(), SymbolNamespace::Package { manager, .. } if manager == "npm") {
        return;
    }
    let foreign = foreign_directories(input, &metadata.name);
    let scopes = private_imports::package_scopes(input);
    let private =
        private_imports::reached_modules(input, files, selected, &foreign, metadata, &scopes);
    let reached = entry_imported_modules(files, metadata, entries, selected, &foreign);
    let mut modules = held_modules(prepared);
    let relative_types = metadata
        .exports
        .as_ref()
        .map(|exports| {
            relative_type_modules(input, files, exports, entries, selected, prepared, &foreign)
        })
        .unwrap_or_default();
    // The declaration script's path is known before a compiler version selects an entry.
    let versioned_script = if metadata.types_versions.is_some() && metadata.exports.is_none() {
        match files.unversioned_types(metadata) {
            Entry::File(path) if is_declaration_file(path.as_str()) => Some(path),
            _ => None,
        }
    } else {
        None
    };
    for file in selected {
        let Some(language) = module_language(file.syntax.language()) else {
            continue;
        };
        if entries.contains(&(language, file.path.clone()))
            || !selected_source_is_valid(files, file)
            || (is_foreign(file.path.as_str(), &foreign) && !private.contains(file.path))
        {
            continue;
        }
        let path = file.path.as_str();
        // A declaration file's ambient modules name no module for the file itself.
        let ambient = declaration_anchors(input, file, None);
        if prepared
            .anchors
            .get(path)
            .is_some_and(|anchors| **anchors != ambient)
        {
            continue;
        }
        let script = is_script(file);
        if script && versioned_script.as_ref() != Some(file.path) {
            continue;
        }
        let module = format!("{}/{path}", metadata.name);
        let exported = metadata
            .exports
            .as_ref()
            .is_some_and(|exports| exports.spells_other_file(path, language));
        if (exported && !relative_types.contains(file.path))
            || modules
                .get(&(language.name().to_owned(), module.clone()))
                .is_some_and(|holder| holder.as_deref() != Some(path))
        {
            prepared.unresolved_exports = true;
            continue;
        }
        prepared.anchors.remove(path);
        let mut anchors = declaration_anchors(input, file, Some(&module));
        let class_members = class_member_identities(file, &anchors);
        let commonjs = language == ShippedLanguage::JavaScript
            && private_imports::is_commonjs(file, metadata, &scopes);
        let physical = module_scoped_anchors(
            input,
            file,
            &mut anchors,
            &ambient,
            &class_members,
            commonjs,
        );
        let ambient_public = script || reached.contains(file.path);
        if prepare_anchors(
            input,
            file,
            &module,
            anchors.into(),
            class_members,
            prepared,
        ) {
            if !physical.is_empty() {
                let anchors = prepared.scoped_anchors.entry(path.to_owned()).or_default();
                std::sync::Arc::make_mut(anchors).extend(physical);
            }
            modules.insert((language.name().to_owned(), module), Some(path.to_owned()));
            let restricted = metadata.exports.is_some() || script || private.contains(file.path);
            record_ambient_names(file, &ambient, restricted, ambient_public, prepared);
        }
    }
}

/// Records which ambient names of a placed file stay public. A restricted file keeps them
/// all when it is loaded and none otherwise; a deep-importable file no entry loads withdraws
/// its ambient roots. Relative augmentations take their identities once every module is
/// placed, so their names are taken from the syntax and follow the other ambient modules.
fn record_ambient_names(
    file: &SelectedFile<'_>,
    ambient: &BTreeMap<String, SymbolAddress>,
    restricted: bool,
    loaded: bool,
    prepared: &mut PreparedModule,
) {
    let augmentations = super::relative_augmentations(file)
        .map(|(symbol, _)| symbol.qualified_name.clone())
        .collect::<BTreeSet<_>>();
    let path = file.path.as_str().to_owned();
    if restricted {
        let names = if loaded {
            ambient.keys().cloned().chain(augmentations).collect()
        } else {
            BTreeSet::new()
        };
        prepared.unreached_modules.insert(path, names);
    } else if !(loaded || ambient.is_empty() && augmentations.is_empty()) {
        prepared
            .withdrawn_ambient_roots
            .insert(path, ambient_roots(file));
    }
}

fn ambient_roots(file: &SelectedFile<'_>) -> BTreeSet<String> {
    file.syntax
        .symbols()
        .iter()
        .filter(|symbol| super::declared_module_name(symbol, file.source).is_some())
        .map(|symbol| symbol.qualified_name.clone())
        .collect()
}

/// Imports, re-exports and reference paths rooted in package entries load augmentations.
/// Script-level ambient modules do not depend on this walk.
fn entry_imported_modules(
    files: &PackageFiles<'_>,
    metadata: &PackageMetadata,
    entries: &BTreeSet<(ShippedLanguage, ProjectPath)>,
    selected: &[SelectedFile<'_>],
    foreign: &BTreeSet<String>,
) -> BTreeSet<ProjectPath> {
    let available = selected
        .iter()
        .filter(|file| {
            ShippedLanguage::of(file.syntax.language()).is_some_and(ShippedLanguage::is_typescript)
                && selected_source_is_valid(files, file)
                && !is_foreign(file.path.as_str(), foreign)
        })
        .map(|file| (file.path, file))
        .collect::<BTreeMap<_, _>>();
    let mut pending = entries
        .iter()
        .filter(|(language, _)| *language == ShippedLanguage::TypeScript)
        .map(|(_, path)| path.clone())
        .collect::<Vec<_>>();
    if let Some(exports) = &metadata.exports {
        pending.extend(export_roots(files, exports));
    }
    // Resolution modes that do not read exports still apply typesVersions.
    for loader in [Loader::Module, Loader::CommonJs] {
        pending.extend(files.versioned_type_roots(metadata, loader));
    }
    if let Entry::File(path) = files.unversioned_types(metadata) {
        // Package-root redirects keep the importer mode only in a module package.
        for loader in metadata.root_redirect_loaders() {
            pending.extend(files.versioned_types(metadata, &path, *loader));
        }
        pending.push(path);
    }
    let mut reached = BTreeSet::new();
    while let Some(path) = pending.pop() {
        let Some(file) = available.get(&path) else {
            continue;
        };
        if !reached.insert(path) {
            continue;
        }
        pending.extend(references(file).filter_map(|(kind, reference)| match kind {
            EcmaScriptDirective::Path => files.reference_path(file.path, reference),
            EcmaScriptDirective::Types => files.reference_types(file.path, reference),
            EcmaScriptDirective::Reference => None,
        }));
        pending.extend(module_specifiers(file).filter_map(|range| {
            let specifier = observations::literal_module_name(file.source, range)?;
            files.relative_type_module(file.path, &specifier)
        }));
    }
    reached
}

/// Reachability is independent of the single file chosen to hold a module identity.
fn export_roots(files: &PackageFiles<'_>, exports: &Exports) -> BTreeSet<ProjectPath> {
    let mut roots = BTreeSet::new();
    let mut add = |path: &str| {
        if !super::export_subpath_is_valid(path) {
            return;
        }
        if let Ok(path) = ProjectPath::new(path) {
            roots.insert(path);
        }
        roots.extend(files.export_type_root(path));
    };
    let Exports::Subpaths(routes) = exports else {
        if let Exports::Direct(path) = exports
            && let Some(path) = path.strip_prefix("./")
        {
            add(path);
        }
        return roots;
    };
    for (key, target) in &routes.0 {
        if key != "."
            && !key
                .strip_prefix("./")
                .is_some_and(|path| super::export_subpath_is_valid(&path.replace('*', "pattern")))
        {
            continue;
        }
        let mut pending = vec![target];
        while let Some(next) = pending.pop() {
            match next {
                super::ExportTarget::Direct(path) => {
                    let Some(relative) = path.strip_prefix("./") else {
                        continue;
                    };
                    if !relative.contains('*') {
                        add(relative);
                    } else if key.contains('*') && relative.contains('*') {
                        let patterns = std::iter::once(relative.to_owned())
                            .chain(
                                super::entry::type_substitutions(relative)
                                    .into_iter()
                                    .flatten(),
                            )
                            .collect::<Vec<_>>();
                        for path in files.paths() {
                            for capture in patterns
                                .iter()
                                .filter_map(|pattern| super::target_pattern_match(pattern, path))
                            {
                                // A key with one star stays within this length, and one
                                // with several claims no subpath.
                                let bytes_max = key.len().saturating_add(capture.len());
                                let Some(subpath) =
                                    super::expanded_pattern(key, capture, bytes_max)
                                else {
                                    continue;
                                };
                                if exports
                                    .subpath_claim(&subpath)
                                    .is_some_and(|(claimed, _)| std::ptr::eq(claimed, target))
                                {
                                    add(&relative.replace('*', capture));
                                }
                            }
                        }
                    }
                }
                super::ExportTarget::Conditions(conditions) => {
                    pending.extend(conditions.0.iter().map(|(_, target)| target));
                }
                super::ExportTarget::Alternatives(targets) => pending.extend(targets),
                super::ExportTarget::Unresolved(_) => {}
            }
        }
    }
    roots
}

/// TypeScript processes directives only in the leading comment section of a file.
fn references<'a>(
    file: &'a SelectedFile<'_>,
) -> impl Iterator<Item = (EcmaScriptDirective, &'a str)> {
    let mut leading = file.source.trim_start_matches('\u{feff}');
    std::iter::from_fn(move || {
        loop {
            leading = leading.trim_start();
            if leading.starts_with("//") {
                let (comment, rest) = leading.split_once('\n').unwrap_or((leading, ""));
                leading = rest;
                if let Some(path) = reference(comment) {
                    return Some(path);
                }
            } else {
                let block = leading.strip_prefix("/*")?;
                let (_, rest) = block.split_once("*/")?;
                leading = rest;
            }
        }
    })
}

fn reference(comment: &str) -> Option<(EcmaScriptDirective, &str)> {
    let directive = comment.strip_prefix("///")?.trim().strip_prefix('<')?;
    let attributes = directive.strip_prefix(EcmaScriptDirective::Reference.as_str())?;
    if !attributes.starts_with(char::is_whitespace) {
        return None;
    }
    let mut attributes = attributes.trim().strip_suffix("/>")?.trim();
    let mut path = None;
    while !attributes.is_empty() {
        let (name, value) = attributes.split_once('=')?;
        let value = value.trim_start();
        let quote = value
            .chars()
            .next()
            .filter(|quote| matches!(quote, '\'' | '"'))?;
        let (value, rest) = value.get(1..)?.split_once(quote)?;
        if let Some(kind @ (EcmaScriptDirective::Path | EcmaScriptDirective::Types)) =
            EcmaScriptDirective::parse(name.trim())
            && path.replace((kind, value)).is_some()
        {
            return None;
        }
        if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
            return None;
        }
        attributes = rest.trim_start();
    }
    path
}

/// Places checked file-local scopes without obscuring a separate module binding.
fn module_scoped_anchors(
    input: &ModulePlacementInput<'_>,
    file: &SelectedFile<'_>,
    anchors: &mut BTreeMap<String, SymbolAddress>,
    ambient: &BTreeMap<String, SymbolAddress>,
    class_members: &ScopedIdentityAnchors,
    commonjs: bool,
) -> ScopedIdentityAnchors {
    let scopes = scopes::FileScopes::new(file.syntax, file.source);
    let mut withheld = scopes.repeated_names(file);
    let original_withheld = withheld.clone();
    let arguments =
        scopes.separate_module_argument_properties(file, &mut withheld, anchors, commonjs);
    let lexical = scopes.withheld_lexical_bindings(file, &withheld, anchors);
    let mut physical = scopes.literal_properties(file, &withheld, anchors);
    physical.extend(lexical);
    physical.extend(private_local_identities(file, anchors, true));
    // An exported module binding keeps its plain identity beside scoped shadows.
    withheld.retain(|name| {
        !physical.contains_key(*name)
            || !file
                .syntax
                .export_bindings()
                .unwrap_or_default()
                .iter()
                .any(|binding| {
                    binding.local.is_some_and(|range| {
                        usize::try_from(range.start)
                            .ok()
                            .zip(usize::try_from(range.end).ok())
                            .and_then(|(start, end)| file.source.get(start..end))
                            == Some(*name)
                    })
                })
    });
    physical.extend(arguments);
    if input.release_version().is_some() {
        physical.extend(scopes.withheld_private_return_functions(file, &withheld, anchors));
        super::scoped_returns::place(file, anchors, &mut physical);
    }
    scopes.place_scoped_call_argument_properties(file, &withheld, anchors, &mut physical);
    scopes.place_default_array_properties(file, &withheld, anchors, &mut physical);
    physical.extend(scopes.withheld_union_properties(file, &withheld, anchors));
    physical.extend(scopes.withheld_overload_properties(file, &withheld, anchors, &physical));
    physical.extend(scopes.withheld_conditional_properties(
        file,
        &withheld,
        anchors,
        &physical,
        input.syntax(),
    ));
    scopes.place_mixed_shorthand(file, &withheld, anchors, &mut physical);
    scopes.place_checked_method_return_pairs(file, &withheld, anchors, &mut physical);
    scopes.place_module_assignment_shorthand(file, &withheld, anchors, &mut physical);
    scopes.place_scoped_initializer_children(file, &withheld, anchors, &mut physical);
    scopes.place_disjoint_module_bindings(file, &withheld, anchors, &mut physical);
    scopes.place_module_arrow_properties(file, &withheld, anchors, &mut physical);
    anchors.retain(|name, _| {
        ambient.contains_key(name)
            || class_members.contains_key(name)
            || !super::conflicting_assignment_name(name, &withheld)
    });
    if input.release_version().is_none() {
        return physical;
    }
    let restored = original_withheld
        .difference(&withheld)
        .copied()
        .collect::<BTreeSet<_>>();
    if restored.is_empty() {
        physical.extend(scopes.unplaced_lexical_bindings(file, anchors, &physical));
        return physical;
    }
    let earlier_anchors = anchors
        .iter()
        .filter(|(name, _)| {
            ambient.contains_key(*name) || !super::conflicting_assignment_name(name, &restored)
        })
        .map(|(name, identity)| (name.clone(), identity.clone()))
        .collect();
    let earlier_scopes = physical
        .iter()
        .filter(|(name, _)| !super::conflicting_assignment_name(name, &restored))
        .map(|(name, ordinals)| (name.clone(), ordinals.clone()))
        .collect();
    let earlier = scopes.unplaced_lexical_bindings(file, &earlier_anchors, &earlier_scopes);
    // A restored callable can own prior scope bindings without taking their place.
    // Keep a shared spelling only if it still names an independently placed declaration.
    let shared = file
        .syntax
        .symbols()
        .iter()
        .filter_map(|symbol| {
            let ordinals = earlier.get(&symbol.qualified_name)?;
            (!ordinals.contains_key(&symbol.declaration_ordinal))
                .then_some(symbol.qualified_name.as_str())
        })
        .collect::<BTreeSet<_>>();
    for (name, ordinals) in earlier {
        if !shared.contains(name.as_str()) {
            anchors.remove(&name);
        }
        physical.entry(name).or_default().extend(ordinals);
    }
    physical
}

/// Follow relative imports and re-exports from prepared declaration entries.
/// A physical path is reached once, even when several bindings name it.
fn relative_type_modules(
    input: &ModulePlacementInput<'_>,
    files: &PackageFiles<'_>,
    exports: &Exports,
    entries: &BTreeSet<(ShippedLanguage, ProjectPath)>,
    selected: &[SelectedFile<'_>],
    prepared: &PreparedModule,
    foreign: &BTreeSet<String>,
) -> BTreeSet<ProjectPath> {
    let Exports::Subpaths(routes) = exports else {
        return BTreeSet::new();
    };
    if !routes.0.iter().any(|(key, _)| key.contains('*')) {
        return BTreeSet::new();
    }
    let declarations = selected
        .iter()
        .filter(|file| {
            ShippedLanguage::of(file.syntax.language()).is_some_and(ShippedLanguage::is_typescript)
                && is_declaration_file(file.path.as_str())
                && selected_source_is_valid(files, file)
                && !is_foreign(file.path.as_str(), foreign)
                && !is_script(file)
        })
        .map(|file| (file.path, file))
        .collect::<BTreeMap<_, _>>();
    let mut pending = declarations
        .values()
        .copied()
        .filter(|file| {
            entries.contains(&(ShippedLanguage::TypeScript, file.path.clone()))
                && prepared
                    .anchors
                    .get(file.path.as_str())
                    .is_some_and(|anchors| {
                        anchors.is_empty() || **anchors != declaration_anchors(input, file, None)
                    })
        })
        .collect::<Vec<_>>();
    let mut visited = BTreeSet::new();
    let mut relative = BTreeSet::new();
    while let Some(file) = pending.pop() {
        if !visited.insert(file.path) {
            continue;
        }
        for path in declaration_targets(file, files) {
            let Some(next) = declarations.get(&path).copied() else {
                continue;
            };
            if entries.contains(&(ShippedLanguage::TypeScript, path.clone())) {
                continue;
            }
            if exports.spells_other_file(path.as_str(), ShippedLanguage::TypeScript)
                && !exports.permits_relative_declaration(path.as_str(), files)
            {
                continue;
            }
            if relative.insert(path) {
                pending.push(next);
            }
        }
    }
    relative
}

fn declaration_targets<'a>(
    file: &'a SelectedFile<'_>,
    files: &'a PackageFiles<'_>,
) -> impl Iterator<Item = ProjectPath> + 'a {
    module_specifiers(file).filter_map(|range| {
        let specifier = observations::literal_module_name(file.source, range)?;
        files.relative_declaration(file.path, &specifier)
    })
}

pub(super) fn module_specifiers<'a>(
    file: &'a SelectedFile<'_>,
) -> impl Iterator<Item = rift_syntax::ByteRange> + 'a {
    let reexports = file
        .syntax
        .export_bindings()
        .unwrap_or_default()
        .iter()
        .filter(|binding| binding.container.is_none())
        .filter_map(|binding| binding.source);
    let imports = file
        .syntax
        .static_facts()
        .into_iter()
        .flat_map(rift_syntax::StaticFacts::typescript_module_imports)
        .copied();
    reexports
        .chain(imports)
        .collect::<BTreeSet<_>>()
        .into_iter()
}

/// Whether a TypeScript file is no module: what it declares belongs to the global scope and
/// to the ambient modules it names. A `.mts` or `.cts` source is always a module.
pub(super) fn is_script(file: &SelectedFile<'_>) -> bool {
    ShippedLanguage::of(file.syntax.language()).is_some_and(ShippedLanguage::is_typescript)
        && ![EcmaScriptExtension::Mts, EcmaScriptExtension::Cts]
            .iter()
            .any(|extension| file.path.as_str().ends_with(extension.as_str()))
        && !file
            .syntax
            .static_facts()
            .is_some_and(rift_syntax::StaticFacts::has_javascript_module_statement)
}

/// The file that holds each module an established anchor names, or `None` for a module
/// several files spell.
fn held_modules(prepared: &PreparedModule) -> BTreeMap<(String, String), Option<String>> {
    let mut modules = BTreeMap::new();
    for (path, anchors) in &prepared.anchors {
        for anchor in anchors.values() {
            let Ok(identity) = SymbolAddress::parse(anchor.as_str()) else {
                continue;
            };
            let module = identity.path().specifier();
            modules
                .entry((identity.language().name.clone(), module))
                .and_modify(|holder: &mut Option<String>| {
                    if holder.as_deref() != Some(path) {
                        *holder = None;
                    }
                })
                .or_insert_with(|| Some(path.clone()));
        }
    }
    modules
}

#[derive(Deserialize)]
pub(super) struct NestedManifest {
    pub(super) name: Option<String>,
    #[serde(rename = "type")]
    pub(super) module_type: Option<super::ModuleType>,
}

/// Directories below the package root whose own manifest names another package, or cannot
/// be read.
pub(super) fn foreign_directories(
    input: &ModulePlacementInput<'_>,
    package: &str,
) -> BTreeSet<String> {
    input
        .files()
        .iter()
        .chain(input.context_sources())
        .filter_map(|source| {
            let directory = super::manifest_directory(source.path().as_str())
                .filter(|directory| !directory.is_empty())?;
            let named = (source.text().len() <= input.syntax().source_bytes_max())
                .then(|| serde_json::from_str::<NestedManifest>(source.text()).ok())
                .flatten()
                .map(|manifest| manifest.name.is_none_or(|name| name == package));
            (named != Some(true)).then(|| directory.to_owned())
        })
        .collect()
}

pub(super) fn is_foreign(path: &str, foreign: &BTreeSet<String>) -> bool {
    path.split('/').any(|segment| segment == "node_modules")
        || path
            .match_indices('/')
            .any(|(end, _)| foreign.contains(&path[..end]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rift_syntax::ShippedLanguage;

    #[test]
    fn wildcard_1721_tries_all_captures_with_subpath_specificity() {
        let path = ProjectPath::new("dist/foo.d.ts").expect("declaration path");
        let sources = [crate::PackageSource::new(&path, "")];
        let language = rift_syntax::ShippedLanguage::TypeScript.language();
        let input = ModulePlacementInput::project(
            &SymbolNamespace::Local,
            &language,
            &sources,
            &[],
            &[],
            crate::ExactPackageLimits::new(10, 1024),
        )
        .expect("captured project input");
        let files = PackageFiles::captured(&input);
        for exclusion in ["./*.d", "./foo.d"] {
            let exports: Exports = serde_json::from_value(serde_json::json!({
                "./*": "./dist/*.js", exclusion: null,
            }))
            .expect("exports with an exclusion");
            assert!(
                export_roots(&files, &exports).contains(&path),
                "{exclusion}"
            );
        }
    }

    fn roots_1721(paths: &[&str], exports: serde_json::Value) -> BTreeSet<String> {
        let paths = paths
            .iter()
            .map(|path| ProjectPath::new(*path).expect("package path"))
            .collect::<Vec<_>>();
        let sources = paths
            .iter()
            .map(|path| crate::PackageSource::new(path, ""))
            .collect::<Vec<_>>();
        let language = rift_syntax::ShippedLanguage::TypeScript.language();
        let input = ModulePlacementInput::project(
            &SymbolNamespace::Local,
            &language,
            &sources,
            &[],
            &[],
            crate::ExactPackageLimits::new(10, 1024),
        )
        .expect("captured project input");
        let files = PackageFiles::captured(&input);
        let exports: Exports = serde_json::from_value(exports).expect("exports");
        export_roots(&files, &exports)
            .into_iter()
            .map(|path| path.as_str().to_owned())
            .collect()
    }

    #[test]
    fn export_pattern_1721_names_written_typescript_files_exactly() {
        let roots = roots_1721(
            &["src/a.ts", "src/Button.tsx", "src/c.d.ts"],
            serde_json::json!({ "./*": "./src/*.ts" }),
        );
        assert!(roots.contains("src/a.ts"), "{roots:?}");
        assert!(!roots.contains("src/Button.tsx"), "{roots:?}");
    }

    #[test]
    fn export_target_1721_keeps_written_declaration() {
        for exports in [
            serde_json::json!("./index.d.ts"),
            serde_json::json!({ ".": { "types": "./index.d.ts" } }),
        ] {
            let roots = roots_1721(&["index.d.ts", "index.ts"], exports.clone());
            assert_eq!(
                roots,
                BTreeSet::from(["index.d.ts".to_owned()]),
                "{exports}"
            );
        }
    }
    #[test]
    fn module_entry_language_uses_shipped_dialects() {
        for definition in rift_syntax::definitions() {
            let shipped = definition.shipped();
            let expected = match shipped {
                ShippedLanguage::JavaScript => Some(ShippedLanguage::JavaScript),
                ShippedLanguage::TypeScript | ShippedLanguage::TypeScriptTsx => {
                    Some(ShippedLanguage::TypeScript)
                }
                _ => None,
            };
            assert_eq!(module_language(&shipped.language()), expected);
        }
        let mut language = ShippedLanguage::JavaScript.language();
        language.dialect = Some("tsx".to_owned());
        assert_eq!(module_language(&language), None);
    }
}
