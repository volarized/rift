//! Cargo path dependencies whose library roots belong to the selected project, and the
//! package library each other target of a package links.

use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;
use rift_syntax::{RustAttribute, StaticBindingKind, StaticCall};

use super::super::replay::changed_rows::ChangedRows;
use super::super::replay::lookups::{Asked, Cell, Key, Row, Table, TableName, written_out};
use super::{ArgumentSite, File, Namespaces, Target, Work};
use crate::ModulePlacementInput;
use crate::analyzer::module::{CargoTarget, RustConfigurations};

pub(super) struct LocalCrates {
    /// Call lookup checks this before reading the written path of a possible local call.
    pub(super) linking: Table<String, ()>,
    /// The local crate a crate links under a name.
    pub(super) dependencies: Table<(String, String), LinkedCrate>,
}

/// A local crate that another one links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LinkedCrate {
    /// Its lookup name; a repeated name has no unique target.
    target: Option<String>,
    /// Whether the crate root declares the name with `extern crate`, which makes it an item
    /// of that root too.
    item: bool,
}

impl Row for LinkedCrate {
    fn cells(&self, cells: &mut Vec<Cell>) {
        self.target.cells(cells);
        cells.push(Cell::Count(usize::from(self.item)));
    }
}

impl Default for LocalCrates {
    fn default() -> Self {
        Self {
            linking: Table::new(TableName::LinkingCrates),
            dependencies: Table::new(TableName::CrateDependencies),
        }
    }
}

/// Whether a crate name has one crate root. The passes ask nothing else of the roots.
#[derive(Clone, Copy)]
pub(super) struct SingleRoot(pub(super) bool);

impl Row for SingleRoot {
    fn cells(&self, cells: &mut Vec<Cell>) {
        cells.push(Cell::Count(usize::from(self.0)));
    }
}

/// The tables that follow from the manifests, the crate roots and the module selection.
const CRATE_TABLES: [TableName; 4] = [
    TableName::CrateRoots,
    TableName::CrateKeys,
    TableName::LinkingCrates,
    TableName::CrateDependencies,
];

/// The rows of [`CRATE_TABLES`] in one publication. Every publication makes these tables
/// anew, and their earlier rows tell the next one which of them differ.
#[derive(Debug, Default)]
pub(in crate::static_resolution) struct CrateRows(BTreeMap<(TableName, Key), Box<[Cell]>>);

impl CrateRows {
    pub(super) fn of(namespaces: &Namespaces<'_>) -> Self {
        let mut rows = BTreeMap::new();
        for (name, row) in namespaces.single_roots.prepared_rows() {
            rows.insert((TableName::CrateRoots, name.key()), written_out(row));
        }
        for (path, row) in namespaces.crate_keys.prepared_rows() {
            rows.insert((TableName::CrateKeys, path.key()), written_out(row));
        }
        for (name, row) in namespaces.local_crates.linking.prepared_rows() {
            rows.insert((TableName::LinkingCrates, name.key()), written_out(row));
        }
        for (names, row) in namespaces.local_crates.dependencies.prepared_rows() {
            let at = (TableName::CrateDependencies, names.key());
            rows.insert(at, written_out(row));
        }
        Self(rows)
    }

    /// Lists the rows that differ from the `earlier` ones.
    pub(super) fn list_changes(&self, earlier: &Self, changed: &mut ChangedRows) {
        for table in CRATE_TABLES {
            changed.cover(table);
        }
        for at in self
            .0
            .keys()
            .chain(earlier.0.keys())
            .collect::<BTreeSet<_>>()
        {
            let (before, after) = (earlier.0.get(at), self.0.get(at));
            if before != after {
                let (table, key) = at;
                changed.state_cells(*table, key.clone(), before.cloned(), after.cloned());
            }
        }
    }

    /// The bytes a publication is charged for the rows.
    pub(in crate::static_resolution) fn bytes(&self) -> usize {
        self.0.iter().fold(0, |bytes, ((_, key), cells)| {
            let heap = cells.iter().map(Cell::heap_bytes);
            bytes
                .saturating_add(size_of::<((TableName, Key), Box<[Cell]>)>())
                .saturating_add(key.heap_bytes())
                .saturating_add(size_of_val(cells.as_ref()))
                .saturating_add(heap.fold(0, usize::saturating_add))
        })
    }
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

/// The crate key of each target root that shares its crate name with another crate root, a
/// library or a target of any package: the name, the one of its placement when several
/// targets name the root, with the path of the root. No crate name spells the key, so
/// targets of one name, and a target named after a library, stay separate crates. A
/// target alone under its name keeps the name.
pub(super) fn target_root_keys(
    input: &ModulePlacementInput<'_>,
    files: &BTreeMap<&str, File<'_>>,
    targets: &BTreeMap<String, CargoTarget>,
    work: &mut Work,
) -> BTreeMap<ProjectPath, Vec<String>> {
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
        let Some(file) = files.get(root.as_str()) else {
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
            named.push((file.document.path, root, name));
        }
    }
    for (path, root, name) in named {
        if roots.get(name).is_some_and(|count| *count > 1) {
            keys.insert(path.clone(), vec![format!("{name}@{root}")]);
        }
    }
    keys
}

/// The folder and library crate name of each library root the input's manifests declare.
fn library_packages(input: &ModulePlacementInput<'_>) -> BTreeMap<String, (String, String)> {
    let mut libraries = BTreeMap::new();
    for manifest in input.cargo_manifests().iter() {
        if let Some((_, library, Some(root))) = manifest.library() {
            libraries.insert(root, (manifest.directory().to_owned(), library));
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
        let mut links = BTreeMap::<String, BTreeMap<String, LinkedCrate>>::new();
        if !input.namespace().is_local() || roots.len() < 2 && targets.is_empty() {
            return Some(Self::default());
        }
        let manifests = input.cargo_manifests();
        let mut libraries = BTreeMap::new();
        for manifest in manifests.iter() {
            work.charge();
            if let Some((package, library, Some(root))) = manifest.library()
                && roots.get(&library).copied().flatten() == Some(root.as_str())
            {
                libraries.insert(manifest.directory(), (package, library, root));
            }
        }
        let crates = package_crates(roots, targets, keys, &libraries, work);
        for (&directory, owners) in &crates {
            work.charge();
            let manifest = manifests.at(directory)?.table()?;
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
            for (&(owner, root, library, tested), test) in owners
                .iter()
                .flat_map(|owner| [(owner, false), (owner, true)])
            {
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
                    .chain(development.filter(|_| tested || test))
                    .flatten()
                    .filter_map(|(name, dependency)| {
                        work.charge();
                        local_dependency(name, dependency, directory, workspace, &libraries, work)
                    })
                    .filter(|(_, target)| *target != owner);
                let mut names = BTreeMap::new();
                for (alias, target) in linked.into_iter().chain(declared) {
                    names
                        .entry(alias)
                        .and_modify(|previous: &mut Option<String>| {
                            if previous.as_ref() != Some(target) {
                                *previous = None;
                            }
                        })
                        .or_insert_with(|| Some(target.clone()));
                }
                let names = linked_names(&names, file, prelude, work);
                if !names.is_empty() {
                    let key = if test {
                        super::test_build::test_key(owner)
                    } else {
                        owner.to_owned()
                    };
                    links.entry(key).or_default().extend(names);
                }
            }
        }
        let mut result = Self::default();
        for (owner, names) in links {
            for (name, target) in names {
                result.dependencies.insert((owner.clone(), name), target);
            }
            result.linking.insert(owner, ());
        }
        Some(result)
    }
}

impl<'source> Namespaces<'source> {
    /// A path in a dependency the reader links. A test target still imports
    /// the ordinary library and its ordinary implementations.
    pub(super) fn linked_type(
        &self,
        file: &File<'source>,
        position: u64,
        module: &[String],
        path: &[String],
        work: &mut Work,
    ) -> Option<(Target<'source>, super::ReadCrate<'source>)> {
        let owner = module.first()?;
        let (head, tail) = path.strip_prefix(module)?.split_first()?;
        if tail.is_empty() {
            return None;
        }
        // The type path already names the dependency. Record that name so
        // linking a different crate leaves this file's answers in place.
        let key = self
            .local_crates
            .dependencies
            .get(&(owner.clone(), head.clone()))?
            .target
            .as_ref()?;
        if !self.names_no_module(owner, head)
            || file
                .document
                .source
                .contains(RustAttribute::NoImplicitPrelude.as_str())
        {
            return None;
        }
        let mut linked = vec![key.clone()];
        linked.extend_from_slice(tail);
        let target = self.lookup(file, position, &linked, super::Namespace::Type, work)?;
        Some((target, self.keyed_crate(target, key)))
    }

    pub(super) fn local_crate_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        let position = call.range.start;
        let module = self.module(file, position, work)?;
        let owner = module.first()?;
        if !self.local_crates.linking.contains_key(owner) {
            return None;
        }
        if file.blocked(position) {
            return None;
        }
        let text = file.text(call.callee_range)?;
        let parts = super::path_segments(text.strip_prefix("::").unwrap_or(text), work);
        let site = parts.as_deref().map_or(ArgumentSite::Unknown, |parts| {
            super::owner_site(file, call.callee_range, parts)
        });
        let parts = parts.as_deref()?;
        let spelled = self.spelled_parts(file, position, parts, true, work);
        let of_root = spelled.is_none();
        let mut path = match spelled {
            Some(path) => path,
            None => self
                .resolved_path(file, position, parts, work)?
                .get(1..)?
                .to_vec(),
        };
        let (head, tail) = path.split_first_mut()?;
        if tail.is_empty() {
            return None;
        }
        let linked = self
            .local_crates
            .dependencies
            .get(&(owner.clone(), head.clone()))?;
        if of_root && !(linked.item && self.names_no_module(owner, head)) {
            return None;
        }
        let target = linked.target.as_ref()?;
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

    /// Whether no module and no type of the root of the crate `owner` has the name `item`.
    fn names_no_module(&self, owner: &str, item: &str) -> bool {
        let path = [owner.to_owned(), item.to_owned()];
        !self.states(TableName::Modules, &path) && !self.has_item(TableName::Types, &path)
    }
}

/// Libraries whose root establishes their crate: package folder to package name, library
/// crate name and library root.
type Libraries<'a> = BTreeMap<&'a str, (String, String, String)>;

/// A crate of a package: its lookup name, its root, the package library it links, and
/// whether it is an example, a test or a benchmark.
type PackageCrate<'a> = (&'a str, &'a str, Option<&'a String>, bool);

/// The local crates among `names` a crate with the root `file` links, by the name its paths
/// give each one. An `extern crate` item of the root adds the name it declares, and hides
/// another crate linked under it.
fn linked_names(
    names: &BTreeMap<String, Option<String>>,
    file: Option<&File<'_>>,
    prelude: bool,
    work: &mut Work,
) -> BTreeMap<String, LinkedCrate> {
    let mut linked = names
        .iter()
        .filter(|(name, _)| prelude || file.is_some_and(|file| declares_extern_crate(file, name)))
        .map(|(name, target)| {
            let target = target.clone();
            (
                name.clone(),
                LinkedCrate {
                    target,
                    item: false,
                },
            )
        })
        .collect::<BTreeMap<_, _>>();
    let Some(file) = file else {
        return linked;
    };
    let root = crate::analyzer::module::rust_file_scope(file.document.source);
    for binding in &file.rust_extern_aliases {
        work.charge();
        let StaticBindingKind::RustExternCrate { crate_name } = binding.kind else {
            continue;
        };
        if root != Some(binding.scope) || file.conditional(crate_name) {
            continue;
        }
        let (Some(declared), Some(name)) = (file.text(crate_name), file.text(binding.name)) else {
            continue;
        };
        if let Some(target) = names.get(declared) {
            let target = target.clone();
            linked.insert(name.to_owned(), LinkedCrate { target, item: true });
        } else {
            linked.remove(name);
        }
    }
    linked
}

/// Whether the crate root `file` declares `extern crate name;` under the crate's own name.
fn declares_extern_crate(file: &File<'_>, name: &str) -> bool {
    file.facts.bindings().iter().any(|binding| {
        matches!(
            binding.kind,
            StaticBindingKind::RustExternCrate { crate_name }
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
