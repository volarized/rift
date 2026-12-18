//! Cargo path dependencies whose library roots belong to the selected project, and the
//! package library each other target of a package links.

use std::collections::{BTreeMap, BTreeSet};

use rift_syntax::{RustAttribute, StaticCall};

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

/// The crate keys each file is declared under, its own crate first, for the files of a
/// target that shares its crate name with the package library.
///
/// Cargo gives the package name to the library and to the binary at `src/main.rs`. Both
/// crates keep that name in their addresses, but each one resolves `crate::` paths in its
/// own module tree and reaches the other only through the library's name. Files of the
/// binary's tree are looked up under a key that no crate name spells; a file both trees
/// declare with `mod` stays in each. Files under the library's own name have no entry.
pub(super) fn crate_keys<'source>(
    input: &ModulePlacementInput<'_>,
    files: &BTreeMap<&'source str, File<'source>>,
    alternatives: &BTreeSet<&str>,
    targets: &BTreeMap<String, CargoTarget>,
    work: &mut Work,
) -> BTreeMap<&'source str, Vec<String>> {
    let mut keys = BTreeMap::<&'source str, Vec<String>>::new();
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
    if keys.is_empty() {
        return keys;
    }
    let rust = || {
        files.iter().filter(|(path, file)| {
            file.language == Some(rift_syntax::ShippedLanguage::Rust)
                && !alternatives.contains(**path)
        })
    };
    let mut declarers = BTreeMap::<Vec<String>, Vec<&'source str>>::new();
    for (&path, file) in rust() {
        for symbol in file.document.facts.symbols() {
            work.charge();
            if rift_syntax::RustSymbolKind::Module.matches(symbol.kind)
                && symbol.body_range.is_none()
                && let Some(module) = (Target {
                    file: file.document,
                    symbol,
                })
                .admitted_path()
            {
                declarers.entry(module).or_default().push(path);
            }
        }
    }
    let mut modules = rust()
        .map(|(&path, file)| (file.document.placement.module_path(), path))
        .filter(|(base, path)| base.len() > 1 && !keys.contains_key(path))
        .collect::<Vec<_>>();
    modules.sort_by_key(|(base, _)| base.len());
    for (base, path) in modules {
        work.charge();
        let mut reached = BTreeSet::new();
        for parent in declarers.get(base).into_iter().flatten() {
            match keys.get(parent) {
                Some(parent) => reached.extend(parent.iter().cloned()),
                None => {
                    reached.insert(base[0].clone());
                }
            }
        }
        if reached.iter().any(|key| *key != base[0]) {
            let own = reached.take(&base[0]);
            keys.insert(path, own.into_iter().chain(reached).collect());
        }
    }
    keys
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
