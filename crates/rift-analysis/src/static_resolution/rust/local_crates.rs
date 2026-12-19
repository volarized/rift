//! Cargo path dependencies whose library roots belong to the selected project, and the
//! package library each other target of a package links.

use std::collections::{BTreeMap, BTreeSet};

use rift_syntax::{RustAttribute, StaticCall, SyntaxSymbol};

use super::{ArgumentSite, File, Namespaces, Target, Work};
use crate::ModulePlacementInput;
use crate::analyzer::module::{CargoTarget, RustConfigurations, cargo_library_target};

#[derive(Default)]
pub(super) struct LocalCrates {
    // A repeated extern name has no unique target.
    dependencies: BTreeMap<String, BTreeMap<String, Option<String>>>,
}

/// The crate root of each crate name, from the files at the root of its module tree. Roots
/// of several packages leave the name without a root.
pub(super) fn crate_roots<'source>(
    root_files: BTreeMap<String, BTreeSet<&'source str>>,
    work: &mut Work,
) -> BTreeMap<String, Option<&'source str>> {
    root_files
        .into_iter()
        .map(|(name, roots)| {
            work.charge();
            let root = match Vec::from_iter(roots).as_slice() {
                [root] => Some(*root),
                _ => None,
            };
            (name, root)
        })
        .collect()
}

/// The module files no crate admits, and the crate keys each admitted file is declared
/// under, its own crate first, for the files of a target that shares its crate name with
/// the package library. `unadmitted` holds the files of conditional chains the
/// configuration does not admit; the result adds the unselected `#[path]` alternatives.
///
/// Cargo gives the package name to the library and to the binary at `src/main.rs`. Both
/// crates keep that name in their addresses, but each one resolves `crate::` paths in its
/// own module tree and reaches the other only through the library's name. Files of the
/// binary's tree are looked up under a key that no crate name spells; a file both trees
/// declare with `mod` stays in each. Files under the library's own name have no entry.
///
/// Several files at one module path are `#[path]` alternatives. Each crate selects among
/// them with its own `mod` items: only the file an active item of that crate names
/// contributes resolved facts and endpoints there, and a file no crate selects keeps its
/// declarations alone. A crate whose selection is unknown (no active item, an unknown
/// condition, or a path relative to an inline module) admits none of the alternatives.
pub(super) fn crate_modules<'source>(
    input: &ModulePlacementInput<'_>,
    files: &BTreeMap<&'source str, File<'source>>,
    mut unadmitted: BTreeSet<&'source str>,
    targets: &BTreeMap<String, CargoTarget>,
    work: &mut Work,
) -> (BTreeSet<&'source str>, BTreeMap<&'source str, Vec<String>>) {
    let mut keys = binary_root_keys(input, files, targets, work);
    let rust = files
        .iter()
        .filter(|(_, file)| file.language == Some(rift_syntax::ShippedLanguage::Rust))
        .collect::<Vec<_>>();
    let mut declarers = BTreeMap::<Vec<String>, Vec<Declaration<'_, 'source>>>::new();
    let mut modules = BTreeMap::<&[String], Vec<&'source str>>::new();
    for &(&path, file) in &rust {
        for symbol in file.document.facts.symbols() {
            work.charge();
            if rift_syntax::RustSymbolKind::Module.matches(symbol.kind)
                && symbol.body_range.is_none()
                && !file.inactive(symbol.item_range)
                && let Some(module) = (Target {
                    file: file.document,
                    symbol,
                })
                .admitted_path()
            {
                declarers
                    .entry(module)
                    .or_default()
                    .push((path, file, symbol));
            }
        }
        // A crate root is no `mod` item's file: a library and the binary named after its
        // package are two crates, each under its own crate key.
        let base = file.document.placement.module_path();
        if base.len() > 1 && !keys.contains_key(path) {
            modules.entry(base).or_default().push(path);
        }
    }
    let mut ordered = modules.into_iter().collect::<Vec<_>>();
    ordered.sort_by_key(|(base, _)| base.len());
    for (base, paths) in ordered {
        work.charge();
        let library = &base[0];
        // Each crate key reaching this module, with the files its `mod` items select.
        let mut selections = BTreeMap::<String, Option<BTreeSet<String>>>::new();
        for &(parent, file, symbol) in declarers.get(base).into_iter().flatten() {
            work.charge();
            let selected = selected_file(file, symbol);
            let reached = keys
                .get(parent)
                .filter(|_| !unadmitted.contains(parent))
                .map_or_else(|| vec![library.clone()], Clone::clone);
            for key in reached {
                let selection = selections
                    .entry(key)
                    .or_insert_with(|| Some(BTreeSet::new()));
                match (selection.as_mut(), &selected) {
                    (Some(files), Some(path)) => {
                        files.insert(path.clone());
                    }
                    _ => *selection = None,
                }
            }
        }
        let mut admitted = BTreeMap::<&'source str, BTreeSet<String>>::new();
        if let [path] = paths.as_slice() {
            // Only the crates whose module trees declare the file compile it.
            admitted
                .entry(path)
                .or_default()
                .extend(selections.into_keys());
        } else {
            for (key, selection) in selections {
                let chosen = selection
                    .iter()
                    .flatten()
                    .filter(|selected| paths.contains(&selected.as_str()))
                    .collect::<Vec<_>>();
                if let [chosen] = chosen.as_slice()
                    && let Some(&path) = paths.iter().find(|path| **path == chosen.as_str())
                {
                    admitted.entry(path).or_default().insert(key);
                }
            }
            unadmitted.extend(paths.iter().filter(|path| !admitted.contains_key(*path)));
        }
        for (path, mut reached) in admitted {
            if reached.iter().any(|key| key != library) {
                let own = reached.take(library);
                keys.insert(path, own.into_iter().chain(reached).collect());
            }
        }
    }
    (unadmitted, keys)
}

/// The crate key of each binary root that shares its crate name with its package library.
fn binary_root_keys<'source>(
    input: &ModulePlacementInput<'_>,
    files: &BTreeMap<&'source str, File<'source>>,
    targets: &BTreeMap<String, CargoTarget>,
    work: &mut Work,
) -> BTreeMap<&'source str, Vec<String>> {
    let mut keys = BTreeMap::new();
    if targets.is_empty() {
        return keys;
    }
    let libraries = library_packages(input)
        .into_iter()
        .filter(|(root, _)| files.contains_key(root.as_str()))
        .map(|(root, (directory, library))| (directory, (root, library)))
        .collect::<BTreeMap<_, _>>();
    for (root, target) in targets {
        work.charge();
        let Some((library_root, library)) = libraries.get(&target.package) else {
            continue;
        };
        if root != library_root
            && target.crates.contains(library)
            && let Some((&path, _)) = files.get_key_value(root.as_str())
        {
            keys.insert(path, vec![format!("{library}@{root}")]);
        }
    }
    keys
}

/// A `mod` item without a body, with the file that declares it.
type Declaration<'a, 'source> = (&'source str, &'a File<'source>, &'source SyntaxSymbol);

/// The file a `mod` item selects with a literal `#[path]` outside any inline module, or
/// `None` when its selection is unknown.
fn selected_file(file: &File<'_>, symbol: &SyntaxSymbol) -> Option<String> {
    match &symbol.module_path {
        Some(rift_syntax::RustModulePath::Literal { path, .. })
            if symbol.container.is_none() && !file.conditional(symbol.item_range) =>
        {
            let directory = file
                .document
                .path
                .as_str()
                .rsplit_once('/')
                .map_or("", |(directory, _)| directory);
            Some(if directory.is_empty() {
                path.as_str().to_owned()
            } else {
                format!("{directory}/{}", path.as_str())
            })
        }
        _ => None,
    }
}

/// The folder and library crate name of each library root the input's manifests declare.
fn library_packages(input: &ModulePlacementInput<'_>) -> BTreeMap<String, (String, String)> {
    let mut libraries = BTreeMap::new();
    for source in input.files().iter().chain(input.context_sources()) {
        let path = source.path().as_str();
        let directory = if path == "Cargo.toml" {
            ""
        } else if let Some(directory) = path.strip_suffix("/Cargo.toml") {
            directory
        } else {
            continue;
        };
        if source.text().len() > input.syntax().source_bytes_max() {
            continue;
        }
        if let Some((_, library, Some(root))) = cargo_library_target(directory, source.text()) {
            libraries.insert(root, (directory.to_owned(), library));
        }
    }
    libraries
}

impl LocalCrates {
    pub(super) fn from_manifests(
        input: &ModulePlacementInput<'_>,
        roots: &BTreeMap<String, Option<&str>>,
        targets: &BTreeMap<String, CargoTarget>,
        keys: &BTreeMap<&str, Vec<String>>,
        files: &BTreeMap<&str, File<'_>>,
        work: &mut Work,
    ) -> Option<Self> {
        let mut result = Self::default();
        if !input.namespace().is_local() || roots.len() < 2 && targets.is_empty() {
            return Some(result);
        }
        let mut manifests = BTreeMap::new();
        let mut libraries = BTreeMap::new();
        for source in input.files().iter().chain(input.context_sources()) {
            work.charge();
            let path = source.path().as_str();
            let directory = if path == "Cargo.toml" {
                ""
            } else if let Some(directory) = path.strip_suffix("/Cargo.toml") {
                directory
            } else {
                continue;
            };
            if source.text().len() > input.syntax().source_bytes_max() {
                continue;
            }
            let Ok(manifest) = toml::from_str::<toml::Table>(source.text()) else {
                continue;
            };
            manifests.insert(directory, manifest);
            if let Some((package, library, Some(root))) =
                cargo_library_target(directory, source.text())
                && roots.get(&library).copied().flatten() == Some(root.as_str())
            {
                libraries.insert(directory, (package, library, root));
            }
        }
        let crates = package_crates(roots, targets, keys, &libraries, work);
        for (&directory, owners) in &crates {
            work.charge();
            let manifest = manifests.get(directory)?;
            let (workspace, edition) = RustConfigurations::workspace_edition(
                directory,
                manifest.get("package")?.as_table()?,
                &manifests,
                &mut || work.charge(),
            );
            if !matches!(edition, Some("2018" | "2021" | "2024")) {
                continue;
            }
            let dependencies = manifest.get("dependencies").and_then(toml::Value::as_table);
            for &(owner, root, library) in owners {
                if files.get(root).is_some_and(|file| {
                    file.document
                        .source
                        .contains(RustAttribute::NoImplicitPrelude.as_str())
                }) {
                    continue;
                }
                let linked = library.map(|library| (library.clone(), library));
                let declared = dependencies
                    .into_iter()
                    .flatten()
                    .filter_map(|(name, dependency)| {
                        work.charge();
                        local_dependency(name, dependency, directory, workspace, &libraries, work)
                    })
                    .filter(|(_, target)| *target != owner);
                for (alias, target) in linked.into_iter().chain(declared) {
                    result
                        .dependencies
                        .entry(owner.to_owned())
                        .or_default()
                        .entry(alias)
                        .and_modify(|previous| {
                            if previous.as_ref() != Some(target) {
                                *previous = None;
                            }
                        })
                        .or_insert(Some(target.clone()));
                }
            }
        }
        Some(result)
    }
}

impl<'source> Namespaces<'source> {
    pub(super) fn local_crate_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if self.local_crates.dependencies.is_empty() {
            return None;
        }
        let position = call.range.start;
        let module = self.module(file, position, work)?;
        let dependencies = self.local_crates.dependencies.get(module.first()?)?;
        if file.blocked(position) {
            return None;
        }
        let text = file.text(call.callee_range)?;
        let parts = super::path_segments(text.strip_prefix("::").unwrap_or(text), work);
        let site = parts.as_deref().map_or(ArgumentSite::Unknown, |parts| {
            super::owner_site(file, call.callee_range, parts)
        });
        let mut path = self.spelled_parts(file, position, parts.as_deref()?, true, work)?;
        let (head, tail) = path.split_first_mut()?;
        if tail.is_empty() {
            return None;
        }
        let target = dependencies.get(head)?.as_ref()?;
        if file
            .document
            .source
            .contains(RustAttribute::NoImplicitPrelude.as_str())
        {
            return None;
        }
        head.clone_from(target);
        self.extern_local_callee(file, call, &path, site, work)
    }
}

/// Libraries whose root establishes their crate: package folder to package name, library
/// crate name and library root.
type Libraries<'a> = BTreeMap<&'a str, (String, String, String)>;

/// A crate of a package: its lookup name, its root, and the package library it links.
type PackageCrate<'a> = (&'a str, &'a str, Option<&'a String>);

/// Each package's crates, with their roots and the package library each one links: the
/// library itself, and each other target whose crate has its root. Cargo links the package
/// library into the other targets under its crate name; a binary that shares that name,
/// as `src/main.rs` does, is looked up under its crate key.
fn package_crates<'a>(
    roots: &BTreeMap<String, Option<&str>>,
    targets: &'a BTreeMap<String, CargoTarget>,
    keys: &'a BTreeMap<&str, Vec<String>>,
    libraries: &'a Libraries<'a>,
    work: &mut Work,
) -> BTreeMap<&'a str, Vec<PackageCrate<'a>>> {
    let mut crates = BTreeMap::<&str, Vec<_>>::new();
    for (&directory, (_, library, root)) in libraries {
        crates
            .entry(directory)
            .or_default()
            .push((library.as_str(), root.as_str(), None));
    }
    for (root, target) in targets {
        work.charge();
        let library_name = libraries
            .get(target.package.as_str())
            .map(|(_, library, _)| library);
        for name in &target.crates {
            let owner = if Some(name) == library_name {
                keys.get(root.as_str()).and_then(|keys| keys.first())
            } else {
                Some(name)
            };
            if let Some(owner) = owner
                && roots.get(owner).copied().flatten() == Some(root.as_str())
            {
                crates.entry(target.package.as_str()).or_default().push((
                    owner.as_str(),
                    root.as_str(),
                    library_name,
                ));
            }
        }
    }
    crates
}

fn local_dependency<'a>(
    name: &str,
    dependency: &toml::Value,
    directory: &str,
    workspace: Option<(&str, &toml::Value)>,
    libraries: &'a Libraries<'_>,
    work: &mut Work,
) -> Option<(String, &'a String)> {
    let (directory, selector) =
        if dependency.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
            let (directory, workspace) = workspace?;
            (directory, workspace.get("dependencies")?.get(name)?)
        } else {
            (directory, dependency)
        };
    if [selector, dependency].into_iter().any(|entry| {
        entry.get("optional").and_then(toml::Value::as_bool) == Some(true)
            || entry.get("git").is_some()
            || entry.get("registry").is_some()
    }) {
        return None;
    }
    let path = RustConfigurations::checked_directory(
        directory,
        selector.get("path")?.as_str()?,
        &mut || work.charge(),
    )?;
    let (package, library, _) = libraries.get(path.as_str())?;
    let selected = selector
        .get("package")
        .map_or(Some(name), toml::Value::as_str)?;
    if selected != package {
        return None;
    }
    let alias = if name == package {
        library.clone()
    } else {
        name.replace('-', "_")
    };
    Some((alias, library))
}
