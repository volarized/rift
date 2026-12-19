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

/// The crate root of each crate name and each target crate key, from the files at the
/// root of its module tree. Library roots of several packages leave their name without a
/// root; a target root that shares its name is alone under its crate key.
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
/// another crate. `unadmitted` holds the files of conditional chains the
/// configuration does not admit; the result adds the unselected `#[path]` alternatives.
///
/// Cargo gives the package name to the library and to the binary at `src/main.rs`, and
/// targets of several packages may share one name, or the name of another package's
/// library. Each crate keeps its name in its addresses, but resolves `crate::` paths in
/// its own module tree and reaches a library only through that library's name. Files of a
/// target's tree are looked up under a key that no crate name spells; a file a library
/// and a target declare with `mod` stays in each. Files under a library's own name have
/// no entry.
///
/// Several files at one module path are `#[path]` alternatives, or the modules of crates
/// that share a name. Each crate selects among them with its own `mod` items: only the
/// file an active item of that crate names, with `#[path]` or at the place rustc reads a
/// plain `mod` item from, contributes resolved facts and endpoints there, and a file no
/// crate selects keeps its declarations alone. A crate whose selection is unknown (no
/// active item, an unknown condition, or an inline module with a `#[path]` of its own)
/// admits none of the alternatives.
pub(super) fn crate_modules<'source>(
    input: &ModulePlacementInput<'_>,
    files: &BTreeMap<&'source str, File<'source>>,
    mut unadmitted: BTreeSet<&'source str>,
    targets: &BTreeMap<String, CargoTarget>,
    work: &mut Work,
) -> (BTreeSet<&'source str>, BTreeMap<&'source str, Vec<String>>) {
    let mut keys = target_root_keys(input, files, targets, work);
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
        // A crate root is no `mod` item's file: a library and each other target are
        // separate crates, each under its own crate key.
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
            let selected =
                selected_file(file, symbol, &paths).or_else(|| default_file(file, symbol, &paths));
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

/// The crate key of each target root that shares its crate name with another crate root, a
/// library or a target of any package: the name, the one of its placement when several
/// targets name the root, with the path of the root. No crate name spells the key, so
/// targets of one name, and a target named after a library, stay separate crates. A
/// target alone under its name keeps the name.
fn target_root_keys<'source>(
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
        .collect::<BTreeMap<_, _>>();
    let package_libraries = libraries
        .values()
        .map(|(directory, library)| (directory, library))
        .collect::<BTreeMap<_, _>>();
    let mut named = Vec::new();
    let mut roots = BTreeMap::<&String, usize>::new();
    for (_, library) in libraries.values() {
        *roots.entry(library).or_default() += 1;
    }
    for (root, target) in targets {
        work.charge();
        let Some((&path, file)) = files.get_key_value(root.as_str()) else {
            continue;
        };
        if libraries.contains_key(root) {
            continue;
        }
        let placed = match file.document.placement.module_path() {
            [name] => Some(name),
            _ => None,
        };
        let name = placed
            .filter(|name| target.crates.contains(*name))
            .or_else(|| {
                package_libraries
                    .get(&target.package)
                    .copied()
                    .filter(|library| target.crates.contains(*library))
            })
            .or_else(|| target.crates.first());
        if let Some(name) = name {
            *roots.entry(name).or_default() += 1;
            named.push((path, root, name));
        }
    }
    for (path, root, name) in named {
        if roots.get(name).is_some_and(|count| *count > 1) {
            keys.insert(path, vec![format!("{name}@{root}")]);
        }
    }
    keys
}

/// A `mod` item without a body, with the file that declares it.
type Declaration<'a, 'source> = (&'source str, &'a File<'source>, &'source SyntaxSymbol);

/// The file a `mod` item selects with a literal `#[path]`, or `None` when its selection
/// is unknown. Inside inline modules the path is relative to the folder those modules
/// name, at one of the two places rustc reads it from; the one among `paths` is selected.
fn selected_file(file: &File<'_>, symbol: &SyntaxSymbol, paths: &[&str]) -> Option<String> {
    let Some(rift_syntax::RustModulePath::Literal { path, .. }) = &symbol.module_path else {
        return None;
    };
    if file.conditional(symbol.item_range) {
        return None;
    }
    let inline = inline_modules(file, symbol)?;
    let places = module_folders(file, &inline)?
        .into_iter()
        .map(|folder| format!("{folder}{}", path.as_str()))
        .collect::<Vec<_>>();
    if inline.is_empty() {
        return places.into_iter().next();
    }
    match places
        .iter()
        .filter(|place| paths.contains(&place.as_str()))
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => places.into_iter().next(),
        [place] => Some((*place).clone()),
        _ => None,
    }
}

/// The file a plain `mod` item names among `paths`: the one at a place rustc reads the
/// module from, beside the declaring file or in the folder named after it, below the
/// folders its inline modules name. `None` when the item has a `#[path]`, is conditional,
/// or names several.
fn default_file(file: &File<'_>, symbol: &SyntaxSymbol, paths: &[&str]) -> Option<String> {
    if !matches!(
        symbol.module_path,
        None | Some(rift_syntax::RustModulePath::Absent)
    ) || file.conditional(symbol.item_range)
    {
        return None;
    }
    let inline = inline_modules(file, symbol)?;
    let module = symbol.name.as_str();
    let places = module_folders(file, &inline)?
        .into_iter()
        .flat_map(|folder| {
            [
                format!("{folder}{module}.rs"),
                format!("{folder}{module}/mod.rs"),
            ]
        })
        .collect::<Vec<_>>();
    match paths
        .iter()
        .filter(|path| places.iter().any(|place| place == **path))
        .collect::<Vec<_>>()
        .as_slice()
    {
        [path] => Some((**path).to_owned()),
        _ => None,
    }
}

/// The names of the inline modules around a `mod` item, outermost first. `None` when one
/// of them has a `#[path]` or a condition, or is no single module of the file: the folder
/// they name is unknown.
fn inline_modules<'a>(file: &File<'a>, symbol: &'a SyntaxSymbol) -> Option<Vec<&'a str>> {
    let mut names = Vec::new();
    let mut container = symbol.container.as_deref();
    while let Some(qualified) = container {
        let module = file.qualified_target(qualified)?.symbol;
        if !rift_syntax::RustSymbolKind::Module.matches(module.kind)
            || module.body_range.is_none()
            || !matches!(
                module.module_path,
                None | Some(rift_syntax::RustModulePath::Absent)
            )
            || file.conditional(module.item_range)
        {
            return None;
        }
        names.push(module.name.as_str());
        container = module.container.as_deref();
    }
    names.reverse();
    Some(names)
}

/// The two folders rustc may read the module files of `file` from below the inline
/// modules `inline`, each with its trailing slash: the folder of the file, as for a crate
/// root or a `mod.rs`, then the folder named after the file.
fn module_folders(file: &File<'_>, inline: &[&str]) -> Option<[String; 2]> {
    let path = file.document.path.as_str();
    let (directory, name) = path
        .rsplit_once('/')
        .map_or(("", path), |(directory, name)| (directory, name));
    let stem = name.strip_suffix(".rs")?;
    let folder = |parts: &[&str]| {
        parts
            .iter()
            .chain(inline)
            .filter(|part| !part.is_empty())
            .flat_map(|part| [*part, "/"])
            .collect::<String>()
    };
    Some([folder(&[directory]), folder(&[directory, stem])])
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
            // Edition 2015 names a linked crate only where the crate root declares it
            // with `extern crate`.
            let prelude = matches!(edition, Some("2018" | "2021" | "2024"));
            let table = |key: &str| manifest.get(key).and_then(toml::Value::as_table);
            let dependencies = table("dependencies");
            let development = table("dev-dependencies");
            for &(owner, root, library, tested) in owners {
                let file = files.get(root);
                if file.is_some_and(|file| {
                    file.document
                        .source
                        .contains(RustAttribute::NoImplicitPrelude.as_str())
                }) {
                    continue;
                }
                let linked = library.map(|library| (library.clone(), library));
                // Cargo links the dev-dependencies into examples, tests and benchmarks.
                let declared = dependencies
                    .into_iter()
                    .chain(development.filter(|_| tested))
                    .flatten()
                    .filter_map(|(name, dependency)| {
                        work.charge();
                        local_dependency(name, dependency, directory, workspace, &libraries, work)
                    })
                    .filter(|(_, target)| *target != owner);
                for (alias, target) in linked.into_iter().chain(declared) {
                    if !prelude && !file.is_some_and(|file| declares_extern_crate(file, &alias)) {
                        continue;
                    }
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

/// A crate of a package: its lookup name, its root, the package library it links, and
/// whether it is an example, a test or a benchmark.
type PackageCrate<'a> = (&'a str, &'a str, Option<&'a String>, bool);

/// Whether the crate root `file` declares `extern crate name;` under the crate's own name.
fn declares_extern_crate(file: &File<'_>, name: &str) -> bool {
    file.facts.bindings().iter().any(|binding| {
        matches!(
            binding.kind,
            rift_syntax::StaticBindingKind::RustExternCrate { crate_name }
                if file.text(crate_name) == Some(name) && file.text(binding.name) == Some(name)
        )
    })
}

/// Each package's crates, with their roots and the package library each one links: the
/// library itself, and each other target, looked up under its crate key when it has one.
/// Cargo links the package library into the other targets under its crate name.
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
            .push((library.as_str(), root.as_str(), None, false));
    }
    for (root, target) in targets {
        work.charge();
        let library = libraries
            .get(target.package.as_str())
            .map(|(_, library, _)| library);
        let owners = match keys.get(root.as_str()) {
            Some(keys) => keys.first().into_iter().collect::<Vec<_>>(),
            None => target.crates.iter().collect(),
        };
        for owner in owners {
            if roots.get(owner).copied().flatten() == Some(root.as_str()) {
                crates.entry(target.package.as_str()).or_default().push((
                    owner.as_str(),
                    root.as_str(),
                    library,
                    target.development,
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
