//! Names dependency and standard-library targets that selected sources spell.
//!
//! A site reaches this pass only after resolution against the selected sources answered
//! nothing. The authored path is expanded through the file's own bindings, and the owner of
//! its root comes from the manifests captured with the selection or from the language's own
//! standard-library names. A declaration identity requires a module boundary established by
//! the import form, the runtime declaration inventory, or an admitted dependency publication.

use rift_syntax::EcmaScriptExtension;
use rift_syntax::ShippedLanguage;
use rift_syntax::{EcmaScriptKeyword, EcmaScriptWellKnownName};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use rift_core::{DeclarationBinding, ReferenceRole, SourceRange, SourceUnitId};
use rift_dependency::StandardLibrary;
use rift_protocol::identity::{SymbolAddress, SymbolNamespace, SymbolPath};
use rift_protocol::read::{EdgeKind, Language};
use rift_syntax::{
    ByteRange, PythonKeyword, PythonModule, StaticBinding, StaticBindingKind, StaticCall,
    StaticCallee,
};

use super::javascript::{ImportKind, ModuleContext, directories};
use super::python_edges::Read;
use super::replay::lookups::{Answering, Cell, Key, Row, Table, TableName, record_answer};
use super::replay::packages::{PackageQuestion, record_package};
use super::{Binding, File, Index, OccurrenceRows, Work};
use crate::ModulePlacementInput;
use crate::analyzer::module::typescript::{
    ModuleReader, PACKAGE_MANIFEST, PackageFileField, PackageRoutes,
};
use crate::analyzer::module::{CargoManifests, RustConfigurations};
use crate::input::DependencyUse;

mod names;
mod sites;

pub(super) use names::{RUST_RUNTIME_CRATES, rust_prelude};

/// The standard library that owns `address` by the first module segment, as this analyzer
/// assigns a target no selected source declares: a Rust runtime crate such as `core`, or a
/// top-level `CPython` module such as `json`. `None` for every other address.
#[must_use]
pub fn standard_library_of(address: &SymbolAddress) -> Option<StandardLibrary> {
    let path = address.path();
    let head = path.module().first()?.as_str();
    match ShippedLanguage::of(&address.language())? {
        ShippedLanguage::Rust => names::RUST_RUNTIME_CRATES
            .contains(&head)
            .then_some(StandardLibrary::Rust),
        ShippedLanguage::Python => names::PYTHON_STANDARD_MODULES
            .binary_search(&head)
            .is_ok()
            .then_some(StandardLibrary::Python),
        _ => None,
    }
}

// A known item establishes both the crate and the boundary before its members.
// Match the module too: std::io::Result is a different item from std::result::Result.
fn prelude_crate(module: &str, item: &str) -> Option<&'static str> {
    let (root, rest) = names::rust_prelude(item)?.split_once("::")?;
    let (expected, name) = rest.split_once("::")?;
    (expected == module && name == item).then_some(root)
}

fn prelude_definition(parts: &[String]) -> Option<Vec<String>> {
    match parts {
        [root, module, version, item, tail @ ..]
            if root == "std"
                && module == "prelude"
                && matches!(
                    version.as_str(),
                    "v1" | "rust_2015" | "rust_2018" | "rust_2021" | "rust_2024"
                ) =>
        {
            if matches!(item.as_str(), "TryFrom" | "TryInto" | "FromIterator")
                && !matches!(version.as_str(), "rust_2021" | "rust_2024")
            {
                return None;
            }
            let mut path = names::rust_prelude(item)?
                .split("::")
                .map(str::to_owned)
                .collect::<Vec<_>>();
            path.extend_from_slice(tail);
            Some(path)
        }
        [root, module, item, ..] => {
            let defining = prelude_crate(module, item)?;
            if root != "std" && root != defining {
                return None;
            }
            let mut path = parts.to_vec();
            defining.clone_into(&mut path[0]);
            Some(path)
        }
        _ => None,
    }
}

/// The defining address of a Rust standard library re-export known to the prelude.
#[must_use]
pub fn rust_standard_definition(address: &SymbolAddress) -> Option<SymbolAddress> {
    if address.language().name != "rust" {
        return None;
    }
    let path = address.path();
    if !(matches!(path.module(), [root, _] if root == "std")
        || matches!(path.module(), [root, module, _] if root == "std" && module == "prelude"))
        || path.declarations().is_empty()
    {
        return None;
    }
    let parts = prelude_definition(path.as_components())?;
    address
        .with_path(&SymbolPath::declaration(
            parts[..2].to_vec(),
            parts[2..].to_vec(),
        ))
        .ok()
}

const CARGO_SECTIONS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
const NPM_SECTIONS: [&str; 4] = [
    "dependencies",
    "devDependencies",
    "peerDependencies",
    "optionalDependencies",
];
/// Dependency entry keys that select a source other than the default registry.
const CARGO_FOREIGN_KEYS: [&str; 4] = ["path", "git", "registry", "registry-index"];
/// Poetry dependency keys that select a source other than the default registry.
const POETRY_FOREIGN_KEYS: [&str; 4] = ["path", "git", "url", "file"];
/// Version specifiers that select a source other than the default registry.
const NPM_FOREIGN_PREFIXES: [&str; 10] = [
    "jsr:",
    "workspace:",
    "file:",
    "link:",
    "portal:",
    "git",
    "http:",
    "https:",
    "github:",
    "catalog:",
];
const NPM_ALIAS_PREFIX: &str = "npm:";
const NODE_SCHEME: &str = "node:";
const BUN_RUNTIME: &str = "bun";

/// Whether Node has a module of its own by this name, which it takes before any package.
pub(super) fn is_node_module(name: &str) -> bool {
    node_module(name).is_some_and(|module| {
        name.starts_with(NODE_SCHEME) || !names::NODE_FLAGGED.contains(&module)
    })
}

fn node_module(specifier: &str) -> Option<&str> {
    let prefixed = specifier.strip_prefix(NODE_SCHEME);
    let module = prefixed.unwrap_or(specifier);
    (names::NODE_BUILTIN_MODULES.binary_search(&module).is_ok()
        || (prefixed.is_some() && names::NODE_PREFIX_ONLY.binary_search(&module).is_ok()))
    .then_some(module)
}

fn bun_module(specifier: &str) -> Option<&str> {
    let module = match specifier {
        "internal/cluster/round_robin_handle" => "internal:cluster/RoundRobinHandle",
        "ffi" => "bun:ffi",
        "ws/lib/websocket" => "ws",
        "abort-controller/polyfill" => "abort-controller",
        _ => specifier,
    };
    names::BUN_BUILTIN_MODULES.binary_search(&module).ok()?;
    Some(module)
}

/// The promises namespace and the subpath expose the same functions.
fn node_path<'a>(module: &'a str, names: &mut Vec<String>) -> &'a str {
    if module == "fs" && names.first().is_some_and(|name| name == "promises") {
        names.remove(0);
        "fs/promises"
    } else {
        module
    }
}

/// The runtime symbol named by a declaration in one of Node's ambient modules.
#[must_use]
pub(crate) fn node_builtin_address(address: &SymbolAddress) -> Option<SymbolAddress> {
    let path = address.path();
    let specifier = path.specifier();
    let mut names = path.declarations().to_vec();
    let module = node_path(node_module(&specifier)?, &mut names);
    SymbolAddress::new(
        &ShippedLanguage::JavaScript.language(),
        &SymbolPath::module_specifier(module, names),
    )
    .ok()
}

const NPM_INSTALL_DIRECTORY: &str = "node_modules";
/// Suffixes of a package entry written in TypeScript.
const TYPESCRIPT_SUFFIXES: [EcmaScriptExtension; 4] = [
    EcmaScriptExtension::Ts,
    EcmaScriptExtension::Tsx,
    EcmaScriptExtension::Mts,
    EcmaScriptExtension::Cts,
];

/// A resolved address with its selected publication owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ExternalTarget {
    pub(super) owner: SymbolNamespace,
    pub(super) address: SymbolAddress,
    pub(super) pin: Option<Box<(DeclarationBinding, rift_protocol::revision::Revision)>>,
}

impl std::ops::Deref for ExternalTarget {
    type Target = SymbolAddress;
    fn deref(&self) -> &Self::Target {
        &self.address
    }
}

/// One source occurrence whose target is owned by a dependency or a standard library.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExternalOccurrence {
    #[serde(with = "super::replay::codec::binding")]
    pub(crate) binding: rift_core::DeclarationBinding,
    #[serde(with = "super::replay::codec::symbol")]
    pub(crate) target: SymbolAddress,
    pub(crate) target_owner: SymbolNamespace,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "super::replay::codec::optional_binding"
    )]
    pub(crate) target_binding: Option<DeclarationBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_revision: Option<rift_protocol::revision::Revision>,
    pub(crate) source_identity: rift_core::FileKey,
    pub(crate) callee_range: ByteRange,
    pub(crate) role: ReferenceRole,
    #[serde(with = "super::replay::codec::optional_symbol")]
    pub(crate) edge_from: Option<rift_protocol::identity::SymbolAddress>,
    pub(crate) edge_kind: Option<EdgeKind>,
    /// Whether an admitted dependency publication declares the target.
    pub(crate) declared: bool,
}

/// What a type written in a JavaScript or TypeScript file names outside the selected sources.
pub(super) enum ExternalTypeUse {
    /// A type a documentation comment of the file declares, which has no edge.
    Declared,
    /// The declaration of a dependency or a standard library.
    Found(Box<ExternalOccurrence>),
    /// A dependency that states no such type.
    Missing,
}

/// Only the selected runtime route can establish an implementation language.
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub(super) struct InstalledEntry {
    package: Option<String>,
    main: String,
    exports: Option<PackageRoutes>,
}

impl InstalledEntry {
    fn select(
        &self,
        suffix: &str,
        reader: ModuleReader,
        conditions: crate::analyzer::module::typescript::ConfiguredConditions<'_>,
        work: &mut Work,
        cancellation: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<(String, &'static str)> {
        let mut budget = rift_core::LoopBudget::new(
            self.exports.as_ref().map_or(0, PackageRoutes::lookup_steps),
        );
        let path = match &self.exports {
            Some(routes) if reader != ModuleReader::Folders => routes
                .runtime_export(suffix, reader, conditions, || {
                    work.charge();
                    if cancellation
                        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed))
                    {
                        return None;
                    }
                    budget.consume().ok()
                })?
                .as_str()
                .to_owned(),
            _ if suffix.is_empty() => self.main.clone(),
            _ => suffix.to_owned(),
        };
        let language = npm_entry_language(&path);
        Some((path, language))
    }
}

/// What the npm manifests of one selection state about packages. The ECMAScript passes read
/// it through [`Owners`], which records what they asked.
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize)]
pub(super) struct NpmPackages {
    /// Directory, then dependency name to public package. A non-registry
    /// dependency still occupies the name in this manifest.
    dependencies: BTreeMap<String, BTreeMap<String, Option<String>>>,
    /// Directories whose `node_modules` folder is known to be absent.
    missing_installs: BTreeSet<String>,
    /// Names of npm packages the selection itself holds.
    selected: BTreeSet<String>,
    /// Directory holding an install folder, then package name to the language its
    /// manifest's entry is written in.
    entries: BTreeMap<String, BTreeMap<String, InstalledEntry>>,
}

/// A name absent from the manifest can name a Bun module. A workspace
/// dependency or private package cannot.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum NpmDependency<'a> {
    Registry(&'a str),
    Installed(&'a str),
    Unobserved,
    Other,
    Absent,
}

/// A missing observation does not establish that a package is absent.
pub(super) fn missing_installs(input: &ModulePlacementInput<'_>) -> BTreeSet<String> {
    input
        .build_paths()
        .into_iter()
        .flatten()
        .filter_map(|(path, state)| {
            let (directory, leaf) = path.0.rsplit_once('/').unwrap_or(("", path.0.as_str()));
            (state.is_none() && leaf == NPM_INSTALL_DIRECTORY)
                .then_some(directory)
                .map(str::to_owned)
        })
        .collect()
}

impl NpmPackages {
    /// Records the package one `package.json` describes: a package the selection holds, or
    /// an installed package with the language of its entry.
    fn describe(
        &mut self,
        directory: &str,
        source: &str,
        manifest: &serde_json::Value,
        work: &mut Work,
    ) -> Option<()> {
        let install = format!("{NPM_INSTALL_DIRECTORY}/");
        let Some(start) = directory.rfind(&install) else {
            let name = manifest.get("name").and_then(serde_json::Value::as_str);
            self.selected.extend(name.map(str::to_owned));
            return Some(());
        };
        let root = directory.get(..start)?;
        if !root.is_empty() && !root.ends_with('/') {
            return Some(());
        }
        let name = directory.get(start.checked_add(install.len())?..)?;
        work.charge();
        let main = manifest
            .get(PackageFileField::Main.name())
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let exports = manifest
            .get(EcmaScriptWellKnownName::Exports.as_str())
            .filter(|value| !value.is_null())
            .map(|_| PackageRoutes::stated_exports(source));
        let entry = InstalledEntry {
            package: manifest
                .get("name")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            main: main.to_owned(),
            exports,
        };
        self.entries
            .entry(root.trim_end_matches('/').to_owned())
            .or_default()
            .insert(name.to_owned(), entry);
        Some(())
    }

    pub(super) fn dependency(&self, directory: &str, name: &str) -> NpmDependency<'_> {
        match directories(directory)
            .find_map(|directory| self.dependencies.get(directory))
            .and_then(|dependencies| dependencies.get(name))
        {
            Some(Some(package)) if !self.selected.contains(package) => {
                NpmDependency::Registry(package)
            }
            None if !self.selected.contains(name) => {
                let mut observed = true;
                for root in directories(directory) {
                    if let Some(entry) =
                        self.entries.get(root).and_then(|entries| entries.get(name))
                    {
                        return entry
                            .package
                            .as_deref()
                            .map_or(NpmDependency::Other, NpmDependency::Installed);
                    }
                    observed &= self.missing_installs.contains(root);
                }
                if observed {
                    NpmDependency::Absent
                } else {
                    NpmDependency::Unobserved
                }
            }
            _ => NpmDependency::Other,
        }
    }

    /// The public name stays independent of the installed implementation.
    pub(super) fn answer(
        &self,
        modules: &ModuleContext,
        from: &str,
        specifier: &str,
        reader: ModuleReader,
        work: &mut Work,
        cancellation: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<(String, &'static str)> {
        let directory = from.rsplit_once('/').map_or("", |(directory, _)| directory);
        let package = dependency_name(specifier)?;
        let suffix = specifier.strip_prefix(package)?.trim_start_matches('/');
        let entry = directories(directory).find_map(|dir| {
            work.charge();
            self.entries.get(dir)?.get(package)
        });
        let Some(entry) = entry else {
            return Some((String::new(), ShippedLanguage::JavaScript.name()));
        };
        entry.select(
            suffix,
            reader,
            modules.added_conditions(from, reader),
            work,
            cancellation,
        )
    }

    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (dependencies, tracker) = self.dependencies.get_heap_size_with_tracker(tracker);
        let (missing, tracker) = self.missing_installs.get_heap_size_with_tracker(tracker);
        let (selected, tracker) = self.selected.get_heap_size_with_tracker(tracker);
        let (languages, tracker) =
            rift_protocol::retained_map_material(&self.entries, tracker, |packages, tracker| {
                rift_protocol::retained_map_material(packages, tracker, |entry, tracker| {
                    let (package, tracker) = entry.package.get_heap_size_with_tracker(tracker);
                    let (main, tracker) = entry.main.get_heap_size_with_tracker(tracker);
                    let main = main.saturating_add(package);
                    let Some(routes) = &entry.exports else {
                        return (main, tracker);
                    };
                    let (routes, tracker) = routes.retained_size(tracker);
                    (main.saturating_add(routes), tracker)
                })
            });
        (
            dependencies
                .saturating_add(missing)
                .saturating_add(selected)
                .saturating_add(languages),
            tracker,
        )
    }
}

/// Registry package and its library root. A name claimed by different
/// libraries in one manifest has no unique owner.
type CargoLibrary = (String, String);
type CargoBindings = BTreeMap<String, Option<CargoLibrary>>;

/// Manifest directory, then the crate name visible in Rust source.
#[derive(Default)]
struct CargoPackages(BTreeMap<String, CargoBindings>);

impl CargoPackages {
    fn read(namespace: &ModulePlacementInput<'_>, work: &mut Work) -> Self {
        let mut admitted = BTreeMap::new();
        for dependency in namespace.dependencies() {
            work.charge();
            if let SymbolNamespace::Package { name, .. } = &dependency.publication().namespace
                && let Some(library) = &dependency.publication().library
                && let Some(binding) = dependency.crate_binding()
            {
                admitted.insert(
                    (dependency.manifest_path(), dependency.name(), name.as_str()),
                    (binding, library.clone()),
                );
            }
        }
        let mut workspace = Vec::new();
        let mut selected = Vec::new();
        let mut patches = Vec::new();
        let manifests = namespace.cargo_manifests();
        let sources = namespace.files().len()
            + namespace.context_sources().len()
            + namespace.shared_sources();
        work.used = work.used.saturating_add(sources);
        for manifest in manifests.iter() {
            let Some(table) = manifest.table() else {
                continue;
            };
            let directory = manifest.directory();
            let (direct, pending) = cargo_dependencies(table, &mut workspace, directory, work);
            if table.contains_key("workspace") || table.contains_key("patch") {
                patches.push((directory.to_owned(), patched_crates(table)));
            }
            selected.push((manifest, direct, pending));
        }
        let mut packages = Self::default();
        for (manifest, mut direct, pending) in selected {
            let directory = manifest.directory();
            for name in pending {
                work.charge();
                if let Some(package) =
                    nearest(&workspace, directory).and_then(|rows| rows.get(&name))
                {
                    direct.insert(name, package.clone());
                }
            }
            let overrides = nearest(&patches, directory);
            let bindings = packages.0.entry(directory.to_owned()).or_default();
            for (name, package) in direct {
                work.charge();
                if overrides.is_some_and(|set| set.contains(&package)) {
                    continue;
                }
                let selector = (manifest.path(), name.as_str(), package.as_str());
                let (binding, library) = admitted
                    .get(&selector)
                    .cloned()
                    .unwrap_or_else(|| (name.replace('-', "_"), package.replace('-', "_")));
                let library = (package, library);
                bindings
                    .entry(binding)
                    .and_modify(|held| {
                        if held.as_ref() != Some(&library) {
                            *held = None;
                        }
                    })
                    .or_insert(Some(library));
            }
        }
        packages
    }

    /// The package a file in `directory` reaches as `name`: only the manifest in the
    /// nearest directory at or above it counts.
    fn package(&self, directory: &str, name: &str) -> Option<&Option<CargoLibrary>> {
        let mut nearest = directory;
        // Each turn removes one path segment.
        loop {
            if let Some(rows) = self.0.get(nearest) {
                return rows.get(name);
            }
            if nearest.is_empty() {
                return None;
            }
            nearest = nearest.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }
}

/// Answers for the directory of a file and a crate name.
impl Answering for CargoPackages {
    fn row_at<'row>(&'row self, key: &'row Key) -> Option<&'row dyn Row> {
        let Key::Pair(directory, name) = key else {
            return None;
        };
        self.package(directory, name)
            .map(|package| package as &dyn Row)
    }

    fn below(&self, _prefix: &[String]) -> bool {
        false
    }

    /// No pass asks for every package.
    fn every_row(&self) -> Vec<Cell> {
        Vec::new()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Environment {
    known: BTreeMap<String, Option<String>>,
    unknown: BTreeSet<String>,
}

impl Row for Environment {
    fn cells(&self, cells: &mut Vec<Cell>) {
        for (root, owner) in &self.known {
            root.cells(cells);
            owner.cells(cells);
        }
        cells.push(Cell::Nothing);
        for name in &self.unknown {
            name.cells(cells);
        }
    }

    fn files(&self, _: &mut dyn FnMut(&str)) {}
}

/// What a Python target outside the selection reads of the owners.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct PythonOwners {
    /// The owner of the selection itself.
    pub(super) owner: Option<SymbolNamespace>,
    /// Normalized names of the distributions a manifest selects from the package registry.
    pub(super) selected: BTreeSet<String>,
    /// Those a manifest selects from another source.
    pub(super) foreign: BTreeSet<String>,
    pub(super) installed: BTreeMap<String, Environment>,
}

impl PythonOwners {
    pub(super) fn bytes(&self) -> usize {
        let names = self
            .selected
            .iter()
            .chain(&self.foreign)
            .chain(self.installed.keys())
            .chain(self.installed.values().flat_map(|env| {
                env.known
                    .keys()
                    .chain(env.known.values().flatten())
                    .chain(&env.unknown)
            }));
        names.fold(std::mem::size_of::<Self>(), |bytes, name| {
            bytes
                .saturating_add(name.capacity())
                .saturating_add(std::mem::size_of::<String>())
        })
    }
}

/// What the npm and Python manifests captured with one selection state of its dependencies.
#[derive(Debug, Default)]
pub(super) struct PackageOwners {
    npm: Arc<NpmPackages>,
    /// Normalized distribution names.
    pypi: BTreeSet<String>,
    /// Normalized distribution names a manifest selects from another source.
    pypi_foreign: BTreeSet<String>,
    /// The work of reading the manifests, beside one unit for each captured file.
    used: usize,
}

impl PackageOwners {
    fn read(namespace: &ModulePlacementInput<'_>) -> Option<Self> {
        let mut owners = Self::default();
        let mut npm = NpmPackages {
            missing_installs: missing_installs(namespace),
            ..NpmPackages::default()
        };
        let workspace = super::javascript_workspaces::WorkspaceRules::captured(namespace);
        let registries = namespace
            .files()
            .iter()
            .chain(namespace.context_sources())
            .filter_map(|source| {
                let path = source.path().as_str();
                let (directory, file) = path.rsplit_once('/').unwrap_or(("", path));
                (file == ".npmrc").then(|| {
                    (
                        directory,
                        rift_dependency::NpmRegistries::from_project(source.text()),
                    )
                })
            })
            .collect::<BTreeMap<_, _>>();
        let mut work = Work::new();
        for source in namespace.files().iter().chain(namespace.context_sources()) {
            let path = source.path().as_str();
            let (directory, name) = path.rsplit_once('/').unwrap_or(("", path));
            match name {
                PACKAGE_MANIFEST => {
                    let Ok(manifest) = serde_json::from_str::<serde_json::Value>(source.text())
                    else {
                        continue;
                    };
                    npm.describe(directory, source.text(), &manifest, &mut work)?;
                    let mut dependencies = npm_dependencies(&manifest, &mut work)?;
                    let project = if workspace.as_ref().is_some_and(|root| root.holds(directory)) {
                        ""
                    } else {
                        directory
                    };
                    if let Some(settings) = registries.get(project) {
                        for package in dependencies.values_mut() {
                            if package
                                .as_deref()
                                .is_some_and(|name| !settings.public(name))
                            {
                                *package = None;
                            }
                        }
                    }
                    npm.dependencies.insert(directory.to_owned(), dependencies);
                }
                "pyproject.toml" => {
                    let Ok(manifest) = toml::from_str::<toml::Table>(source.text()) else {
                        continue;
                    };
                    let mut project = Self::default();
                    pypi_dependencies(&manifest, &mut project, &mut work);
                    // The marker makes a new nearer project invalidate earlier lookups.
                    owners.pypi.insert(project_key(directory, ""));
                    let key = |name: String| project_key(directory, &name);
                    owners.pypi.extend(project.pypi.into_iter().map(key));
                    owners
                        .pypi_foreign
                        .extend(project.pypi_foreign.into_iter().map(key));
                }
                "METADATA" | "PKG-INFO" => {
                    for line in source.text().lines() {
                        work.charge();
                        if line.is_empty() {
                            break;
                        }
                        if let Some(requirement) = line.strip_prefix("Requires-Dist:")
                            && let Some(name) = requirement_name(requirement)
                        {
                            owners.pypi.insert(name);
                        }
                    }
                }
                _ => {}
            }
        }
        owners.npm = Arc::new(npm);
        owners.used = work.used;
        Some(owners)
    }

    /// The npm part is counted with the ECMAScript context, which shares it.
    pub(super) fn bytes(&self) -> usize {
        let names = self.pypi.iter().chain(&self.pypi_foreign);
        names.fold(std::mem::size_of::<Self>(), |bytes, name| {
            bytes
                .saturating_add(std::mem::size_of::<String>())
                .saturating_add(name.len())
        })
    }
}

/// A lookup is specific to the borrowed publication set of one resolution.
/// Cache failures too, including ambiguous paths. Rust witnesses have no dialect.
#[derive(Clone)]
enum Witness {
    Missing,
    Ambiguous,
    Found(Arc<Admitted>),
}

struct Admitted {
    written: SymbolAddress,
    defining: SymbolAddress,
    value: bool,
    binding: Option<DeclarationBinding>,
    revision: rift_protocol::revision::Revision,
}

#[derive(Default)]
struct Publications<'source> {
    entries: Vec<crate::PackageDependency<'source>>,
    paths: Mutex<BTreeMap<DependencyUse, BTreeMap<Vec<String>, Witness>>>,
}

impl Publications<'_> {
    fn lookup(
        &self,
        tail: &[String],
        language: &Language,
        usage: DependencyUse,
        spent: &mut usize,
    ) -> Witness {
        let mut cache = self.paths.lock().unwrap_or_else(PoisonError::into_inner);
        let paths = cache.entry(usage).or_default();
        if let Some(answer) = paths.get(tail) {
            return answer.clone();
        }
        let mut answer = Witness::Missing;
        for dependency in &self.entries {
            let Some((written, declaration, _)) = dependency.export(tail, language, usage, spent)
            else {
                continue;
            };
            if !matches!(answer, Witness::Missing) {
                answer = Witness::Ambiguous;
                break;
            }
            let defining = dependency.defining(written.clone(), spent);
            let contribution = if defining == written {
                Some(declaration)
            } else {
                dependency.declaration(&defining, spent).map(|(row, _)| row)
            };
            let value = contribution.is_some_and(|row| {
                matches!(
                    row.syntax_element_kind.as_deref(),
                    Some(
                        "const_item"
                            | "static_item"
                            | "function_item"
                            | "enum_variant"
                            | "struct_item"
                    )
                )
            });
            let binding = contribution.and_then(|row| {
                let unit = SourceUnitId::parse(row.unit.as_str()).ok()?;
                let range = SourceRange::new(row.range.start, row.range.end).ok()?;
                Some(DeclarationBinding::new(unit, range))
            });
            answer = Witness::Found(Arc::new(Admitted {
                written,
                defining,
                value,
                binding,
                revision: dependency.publication().revision.clone(),
            }));
        }
        paths.insert(tail.to_vec(), answer.clone());
        answer
    }
}

struct NpmPublication<'source> {
    dependency: crate::PackageDependency<'source>,
    exports: BTreeMap<SymbolPath, Option<&'source rift_protocol::index::PackageSymbol>>,
}

/// Dependency owners named by the manifests captured with one selection.
pub(super) struct Owners<'source> {
    cancellation: Option<&'source std::sync::atomic::AtomicBool>,
    owner: SymbolNamespace,
    dependencies: BTreeMap<SymbolNamespace, Publications<'source>>,
    npm: BTreeMap<SymbolNamespace, NpmPublication<'source>>,
    cargo: CargoPackages,
    /// What the npm and Python manifests state.
    pub(super) packages: Arc<PackageOwners>,
    /// Normalized distribution names.
    installed: Table<String, Environment>,
    pypi: Table<String, ()>,
    /// Normalized distribution names a manifest selects from another source.
    pypi_foreign: Table<String, ()>,
}

impl<'source> Owners<'source> {
    /// Every owner input an ECMAScript external target reads.
    pub(super) fn npm_packages(&self) -> Arc<NpmPackages> {
        Arc::clone(&self.packages.npm)
    }

    pub(super) fn python_owners(&self) -> PythonOwners {
        let names = |table: &Table<String, ()>| table.prepared_rows().keys().cloned().collect();
        PythonOwners {
            owner: Some(self.owner.clone()),
            installed: self.installed.prepared_rows().clone(),
            selected: names(&self.pypi),
            foreign: names(&self.pypi_foreign),
        }
    }

    /// Takes over what `held`, of the same manifest files, states.
    pub(super) fn new(
        namespace: &ModulePlacementInput<'source>,
        work: &mut Work,
        held: Option<&Arc<PackageOwners>>,
    ) -> Option<Self> {
        let packages = match held {
            Some(held) => Arc::clone(held),
            None => Arc::new(PackageOwners::read(namespace)?),
        };
        work.used = work.used.saturating_add(packages.used);
        let mut npm = BTreeMap::new();
        let mut dependencies = BTreeMap::<_, Publications<'_>>::new();
        for dependency in namespace.dependencies() {
            let owner = &dependency.publication().namespace;
            if matches!(owner, SymbolNamespace::Package { manager, .. } if manager == "npm") {
                npm.insert(
                    owner.clone(),
                    NpmPublication {
                        dependency: *dependency,
                        exports: dependency.npm_exports(&mut work.used),
                    },
                );
                continue;
            }
            dependencies
                .entry(dependency.publication().namespace.clone())
                .or_default()
                .entries
                .push(*dependency);
        }
        let mut owners = Self {
            cancellation: namespace.package_cancellation,
            owner: namespace.namespace().clone(),
            dependencies,
            npm,
            cargo: CargoPackages::read(namespace, work),
            packages,
            installed: Table::new(TableName::PythonInstalledRoots),
            pypi: Table::new(TableName::PythonDistributions),
            pypi_foreign: Table::new(TableName::PythonForeignDistributions),
        };
        let mut installed = BTreeMap::new();
        for (directory, claims) in namespace.python_imports {
            let mut env = Environment::default();
            for (root, name) in claims {
                work.charge();
                if root.is_empty() {
                    env.unknown.insert(name.clone());
                } else {
                    // A namespace itself is unique only when all portions agree.
                    let parent = root.split_once('/').map(|(head, _)| head);
                    for key in std::iter::once(root.as_str()).chain(parent) {
                        let owner = env
                            .known
                            .entry(key.to_owned())
                            .or_insert_with(|| Some(name.clone()));
                        if owner.as_ref() != Some(name) {
                            *owner = None;
                        }
                    }
                }
            }
            installed.insert(directory.clone(), env);
        }
        owners.installed.set_rows(installed);
        for name in &owners.packages.pypi {
            owners.pypi.insert(name.clone(), ());
        }
        for name in &owners.packages.pypi_foreign {
            owners.pypi_foreign.insert(name.clone(), ());
        }
        Some(owners)
    }

    /// The registry packages the Cargo manifests name, as the passes ask for them.
    pub(super) fn cargo_packages(&self) -> &dyn Answering {
        &self.cargo
    }

    /// Owner and public path of a Rust path whose root no selected source declares.
    fn rust(&self, file: &File<'_>, path: &[String]) -> Option<(SymbolNamespace, Vec<String>)> {
        let (head, tail) = path.split_first()?;
        if names::RUST_RUNTIME_CRATES.contains(&head.as_str()) {
            return Some((StandardLibrary::Rust.symbol_namespace(), path.to_vec()));
        }
        let directory = RustConfigurations::lookup_directory(
            file.document.path.as_str(),
            file.document.placement.rust_package(),
        );
        record_answer(TableName::CargoPackages, || {
            Key::Pair(directory.to_owned(), head.clone())
        });
        if let Some(binding) = self.cargo.package(directory, head) {
            let (package, library) = binding.as_ref()?;
            let mut spelled = vec![library.clone()];
            spelled.extend(tail.iter().cloned());
            return Some((registry_package("cargo", package)?, spelled));
        }
        let prelude = names::rust_prelude(head)?;
        let mut spelled = prelude
            .split("::")
            .map(str::to_owned)
            .collect::<Vec<String>>();
        spelled.extend(tail.iter().cloned());
        Some((StandardLibrary::Rust.symbol_namespace(), spelled))
    }

    /// Owner of a Python module path whose root no selected source declares.
    fn python(&self, file: &str, path: &[String]) -> Option<SymbolNamespace> {
        let root = path.first()?;
        if names::PYTHON_STANDARD_MODULES
            .binary_search(&root.as_str())
            .is_ok()
        {
            return Some(StandardLibrary::Python.symbol_namespace());
        }
        let distribution = normalized_distribution(root);
        let mut directory = file.rsplit_once('/').map_or("", |(parent, _)| parent);
        let selected = loop {
            if let Some(environment) = self.installed.get(directory) {
                let module = path.join("/");
                let mut prefix = module.as_str();
                let name = loop {
                    if let Some(owner) = environment.known.get(prefix) {
                        break owner.as_ref()?;
                    }
                    let Some((parent, _)) = prefix.rsplit_once('/') else {
                        break environment.unknown.get(&distribution)?;
                    };
                    prefix = parent;
                };
                return registry_package("pypi", name);
            }
            if self.pypi.contains_key(project_key(directory, "").as_str()) {
                break project_key(directory, &distribution);
            }
            if directory.is_empty() {
                break distribution.clone();
            }
            directory = directory.rsplit_once('/').map_or("", |(parent, _)| parent);
        };
        if !self.pypi.contains_key(selected.as_str())
            || self.pypi_foreign.contains_key(selected.as_str())
        {
            return None;
        }
        registry_package("pypi", &distribution)
    }

    /// Owner and module segment of an ECMAScript module specifier.
    fn javascript(&self, file: &str, specifier: &str) -> Option<(SymbolNamespace, String)> {
        if !dependency_specifier(specifier) || specifier.ends_with('/') {
            return None;
        }
        let node = node_module(specifier);
        if specifier.starts_with(NODE_SCHEME) || is_node_module(specifier) {
            return Some((StandardLibrary::Node.symbol_namespace(), node?.to_owned()));
        }
        let name = dependency_name(specifier)?;
        let directory = file.rsplit_once('/').map_or("", |(directory, _)| directory);
        record_package(|| PackageQuestion::Dependency(directory.into(), name.into()));
        let dependency = self.packages.npm.dependency(directory, name);
        let bun = bun_module(specifier);
        match dependency {
            NpmDependency::Installed(_) if node.is_none() && bun.is_none() => return None,
            NpmDependency::Registry(package) | NpmDependency::Installed(package) => {
                let module = format!("{package}{}", specifier.get(name.len()..)?);
                return Some((registry_package("npm", package)?, module));
            }
            NpmDependency::Other => return None,
            NpmDependency::Absent | NpmDependency::Unobserved => {}
        }
        if let Some(module) = node {
            return Some((StandardLibrary::Node.symbol_namespace(), module.to_owned()));
        }
        // Only a runtime scheme rules out an unobserved ancestor package.
        if dependency == NpmDependency::Unobserved && !specifier.contains(':') {
            return None;
        }
        Some((
            SymbolNamespace::Runtime {
                runtime: BUN_RUNTIME.to_owned(),
            },
            bun?.to_owned(),
        ))
    }

    /// Check the authored selector before expanding aliases loses the release.
    /// The input has verified that this exact manifest selected the publication.
    fn npm_target(
        &self,
        from: &str,
        specifier: &str,
        owner: &SymbolNamespace,
        path: &SymbolPath,
        work: &mut Work,
    ) -> Option<ExternalTarget> {
        let publication = self.npm.get(owner)?;
        let dependency = publication.dependency;
        let directory = from.rsplit_once('/').map_or("", |(dir, _)| dir);
        let nearest =
            directories(directory).find(|dir| self.packages.npm.dependencies.contains_key(*dir))?;
        let manifest = dependency.manifest_path().as_str();
        if dependency_name(specifier)? != dependency.name()
            || manifest.rsplit_once('/').map_or("", |(dir, _)| dir) != nearest
        {
            return None;
        }
        let written = (*publication.exports.get(path)?)?;
        let address = dependency.defining(written.symbol.clone(), &mut work.used);
        let row = (*publication.exports.get(&address.path())?)?;
        if row.symbol != address {
            return None;
        }
        let unit = SourceUnitId::parse(row.unit.as_str()).ok()?;
        let range = SourceRange::new(row.range.start, row.range.end).ok()?;
        let pin = (
            DeclarationBinding::new(unit, range),
            dependency.publication().revision.clone(),
        );
        Some(ExternalTarget {
            owner: owner.clone(),
            address,
            pin: Some(Box::new(pin)),
        })
    }

    fn rust_identity(
        &self,
        owner: SymbolNamespace,
        language: &Language,
        spelled: Vec<String>,
        prelude: bool,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<ExternalTarget> {
        if spelled.len() == 1 {
            if role == ReferenceRole::Read {
                return None;
            }
            return self.identity(owner, language, &SymbolPath::from_module(spelled));
        }
        if matches!(owner, SymbolNamespace::Runtime { .. }) {
            let namespace_len = match (prelude, spelled.len(), role) {
                (_, _, ReferenceRole::Read) => names::rust_value_boundary(&spelled)?,
                (true, 3.., _) | (false, 3, _) => 2,
                (false, 4, ReferenceRole::Call) if names::rust_formatting_trait(&spelled) => 2,
                (false, 2, ReferenceRole::Import) => {
                    return self.identity(owner, language, &SymbolPath::from_module(spelled));
                }
                (false, 2, _) => 1,
                _ => return None,
            };
            let (namespace, declarations) = spelled.split_at(namespace_len);
            return self.identity(
                owner,
                language,
                &SymbolPath::declaration(namespace.to_vec(), declarations.to_vec()),
            );
        }
        if let Some(publications) = self.dependencies.get(&owner) {
            let mut spent = 0;
            let answer = publications.lookup(
                &spelled[1..],
                language,
                DependencyUse::for_role(role),
                &mut spent,
            );
            work.used = work.used.saturating_add(spent);
            match answer {
                Witness::Found(row) => {
                    if role == ReferenceRole::Read && (!row.value || row.binding.is_none()) {
                        return None;
                    }
                    return Some(ExternalTarget {
                        owner,
                        address: row.written.clone(),
                        pin: None,
                    });
                }
                Witness::Ambiguous => return None,
                Witness::Missing => {}
            }
        }
        if matches!(role, ReferenceRole::Call | ReferenceRole::Type)
            && let [root, name] = spelled.as_slice()
        {
            return self.identity(
                owner,
                language,
                &SymbolPath::declaration(vec![root.clone()], vec![name.clone()]),
            );
        }
        None
    }

    fn identity(
        &self,
        owner: SymbolNamespace,
        language: &Language,
        path: &SymbolPath,
    ) -> Option<ExternalTarget> {
        if owner == self.owner {
            return None;
        }
        Some(ExternalTarget {
            pin: None,
            address: crate::PackageAnalyzer::symbol_address(&owner, language, path).ok()?,
            owner,
        })
    }
}

/// The installation folder as written, including the scope but excluding the subpath.
fn dependency_name(specifier: &str) -> Option<&str> {
    let mut parts = specifier.split('/');
    let first = parts.next()?;
    if first.starts_with('@') {
        let second = parts.next()?;
        if first.len() == 1 || second.is_empty() {
            return None;
        }
        specifier.get(..first.len() + 1 + second.len())
    } else {
        Some(first)
    }
}

fn dependency_specifier(specifier: &str) -> bool {
    !specifier.is_empty() && !specifier.starts_with(['.', '/', '#'])
}

/// Defines a package in its manager's default registry, or nothing for a name the
/// identity grammar does not spell.
fn registry_package(manager: &str, name: &str) -> Option<SymbolNamespace> {
    let registry = SymbolNamespace::default_registry(manager)?;
    SymbolNamespace::registry_package(manager, registry, name).ok()
}

/// Rows of the manifest in the nearest directory at or above `directory`.
fn nearest<'rows, T>(manifests: &'rows [(String, T)], directory: &str) -> Option<&'rows T> {
    manifests
        .iter()
        .filter(|(root, _)| {
            root.is_empty()
                || directory == root
                || directory
                    .strip_prefix(root.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|(root, _)| root.len())
        .map(|(_, rows)| rows)
}

/// The registry package one Cargo dependency entry selects, or nothing for an entry
/// that names a path, a Git source, or another registry.
fn cargo_package(name: &str, entry: &toml::Value) -> Option<String> {
    match entry {
        toml::Value::String(_) => Some(name.to_owned()),
        toml::Value::Table(table) => {
            if CARGO_FOREIGN_KEYS
                .iter()
                .any(|key| table.contains_key(*key))
            {
                return None;
            }
            Some(
                table
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(name)
                    .to_owned(),
            )
        }
        _ => None,
    }
}

pub(crate) fn patched_crates(manifest: &toml::Table) -> BTreeSet<String> {
    manifest
        .get("patch")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
        .filter(|(registry, _)| {
            matches!(
                registry.as_str(),
                "crates-io"
                    | "https://github.com/rust-lang/crates.io-index"
                    | "sparse+https://index.crates.io/"
            )
        })
        .filter_map(|(_, rows)| rows.as_table())
        .flatten()
        .map(|(name, entry)| {
            entry
                .get("package")
                .and_then(toml::Value::as_str)
                .unwrap_or(name)
                .to_owned()
        })
        .collect()
}

type CargoRows = (BTreeMap<String, String>, Vec<String>);

/// Direct registry dependencies by manifest key, and the names inherited from a workspace.
fn cargo_dependencies(
    manifest: &toml::Table,
    workspace: &mut Vec<(String, BTreeMap<String, String>)>,
    directory: &str,
    work: &mut Work,
) -> CargoRows {
    let mut direct = BTreeMap::new();
    let mut inherited = Vec::new();
    let targets = manifest
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(toml::Table::values)
        .filter_map(toml::Value::as_table);
    for table in std::iter::once(manifest).chain(targets) {
        for section in CARGO_SECTIONS {
            let Some(entries) = table.get(section).and_then(toml::Value::as_table) else {
                continue;
            };
            for (name, entry) in entries {
                work.charge();
                let inherits = entry
                    .get("workspace")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false);
                if inherits {
                    inherited.push(name.clone());
                } else if let Some(package) = cargo_package(name, entry) {
                    direct.insert(name.clone(), package);
                }
            }
        }
    }
    let shared = manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(toml::Value::as_table);
    if let Some(entries) = shared {
        let mut rows = BTreeMap::new();
        for (name, entry) in entries {
            work.charge();
            if let Some(package) = cargo_package(name, entry) {
                rows.insert(name.clone(), package);
            }
        }
        workspace.push((directory.to_owned(), rows));
    }
    let patched = patched_crates(manifest);
    direct.retain(|_, package| !patched.contains(package));
    (direct, inherited)
}

/// All registry package names and aliases across the publication. Two packages
/// may use the same local alias for different crates.
pub(crate) fn registry_crates(manifests: &CargoManifests) -> BTreeSet<String> {
    let mut work = Work::new();
    let mut shared = Vec::new();
    let mut names = BTreeSet::new();
    let mut include = |rows: BTreeMap<String, String>| {
        for (alias, package) in rows {
            names.insert(alias.replace('-', "_"));
            names.insert(package.replace('-', "_"));
        }
    };
    for manifest in manifests.iter() {
        if let Some(table) = manifest.table() {
            include(cargo_dependencies(table, &mut shared, manifest.directory(), &mut work).0);
        }
    }
    for (_, rows) in shared {
        include(rows);
    }
    names
}

fn npm_dependencies(
    manifest: &serde_json::Value,
    work: &mut Work,
) -> Option<BTreeMap<String, Option<String>>> {
    let mut rows = BTreeMap::new();
    for section in NPM_SECTIONS {
        let Some(entries) = manifest.get(section).and_then(serde_json::Value::as_object) else {
            continue;
        };
        for (name, selector) in entries {
            work.charge();
            let Some(selector) = selector.as_str() else {
                continue;
            };
            if let Some(alias) = selector.strip_prefix(NPM_ALIAS_PREFIX) {
                let package = match alias.rfind('@') {
                    Some(0) | None => alias,
                    Some(end) => alias.get(..end)?,
                };
                rows.insert(name.clone(), Some(package.to_owned()));
            } else if !NPM_FOREIGN_PREFIXES
                .iter()
                .any(|prefix| selector.starts_with(prefix))
                && !selector.contains('/')
            {
                rows.insert(name.clone(), Some(name.clone()));
            } else {
                rows.entry(name.clone()).or_default();
            }
        }
    }
    Some(rows)
}

/// Language a package's runtime entry is written in: TypeScript when `main`, `module` or a
/// runtime `exports` branch names a TypeScript source, else JavaScript.
///
/// Declaration files and the `types` condition describe types alone; they never decide
/// what a call runs.
fn npm_entry_language(path: &str) -> &'static str {
    if !super::is_declaration_file(path)
        && TYPESCRIPT_SUFFIXES
            .iter()
            .any(|suffix| path.ends_with(suffix.as_str()))
    {
        ShippedLanguage::TypeScript.name()
    } else {
        ShippedLanguage::JavaScript.name()
    }
}

/// Distribution names a captured manifest selects from the default registry.
#[must_use]
pub fn python_distributions(text: &str) -> BTreeSet<String> {
    let mut owners = PackageOwners::default();
    if let Ok(manifest) = toml::from_str::<toml::Table>(text) {
        pypi_dependencies(&manifest, &mut owners, &mut Work::new());
    }
    owners
        .pypi
        .retain(|name| !owners.pypi_foreign.contains(name));
    owners.pypi
}

fn project_key(directory: &str, name: &str) -> String {
    format!("{directory}/{name}")
}

fn pypi_dependencies(manifest: &toml::Table, owners: &mut PackageOwners, work: &mut Work) {
    project_requirements(manifest, owners, work);
    let tools = manifest.get("tool");
    let indexes = tools
        .and_then(|tool| tool.get("uv"))
        .and_then(toml::Value::as_table)
        .map(rift_dependency::UvIndexes::from_table)
        .unwrap_or_default();
    work.used = work.used.saturating_add(indexes.source_count());
    let foreign_uv = |name: &str| !indexes.public(name);
    let poetry = tools.and_then(|tool| tool.get("poetry"));
    let primary = poetry
        .and_then(|poetry| poetry.get("source"))
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .any(|entry| {
            let name = entry.get("name").and_then(toml::Value::as_str);
            let priority = entry.get("priority").and_then(toml::Value::as_str);
            !name.is_some_and(|name| name.eq_ignore_ascii_case("pypi"))
                && priority.is_none_or(|priority| priority.eq_ignore_ascii_case("primary"))
        });
    owners.pypi_foreign.extend(
        owners
            .pypi
            .iter()
            .filter(|name| primary || foreign_uv(name))
            .cloned(),
    );
    let groups = poetry
        .and_then(|poetry| poetry.get("group"))
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(toml::Table::values);
    let dependencies = poetry
        .into_iter()
        .chain(groups)
        .filter_map(|group| group.get("dependencies").and_then(toml::Value::as_table));
    for (name, selector) in dependencies.flatten() {
        work.charge();
        // One dependency can list several constraints, each with its own source.
        let constraints = selector
            .as_array()
            .map_or(std::slice::from_ref(selector), Vec::as_slice);
        let foreign = constraints.iter().any(|constraint| {
            let source = constraint.get("source").and_then(toml::Value::as_str);
            source.map_or(
                primary || foreign_uv(&normalized_distribution(name)),
                |name| !name.eq_ignore_ascii_case("pypi"),
            ) || POETRY_FOREIGN_KEYS
                .iter()
                .any(|key| constraint.get(*key).is_some())
        });
        if foreign {
            owners.pypi_foreign.insert(normalized_distribution(name));
        } else if rift_protocol::language::ShippedLanguage::from_identity_segment(name)
            != Some(rift_protocol::language::ShippedLanguage::Python)
        {
            owners.pypi.insert(normalized_distribution(name));
        }
    }
}

fn project_requirements(manifest: &toml::Table, owners: &mut PackageOwners, work: &mut Work) {
    let project = manifest.get("project").and_then(toml::Value::as_table);
    let direct = project
        .and_then(|project| project.get("dependencies"))
        .and_then(toml::Value::as_array);
    let groups = [
        project.and_then(|project| project.get("optional-dependencies")),
        manifest.get("dependency-groups"),
    ];
    let grouped = groups
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_table)
        .flat_map(toml::Table::values)
        .filter_map(toml::Value::as_array);
    for requirements in direct.into_iter().chain(grouped) {
        for requirement in requirements {
            work.charge();
            if let Some(name) = requirement.as_str().and_then(requirement_name) {
                owners.pypi.insert(name);
            }
        }
    }
}

/// The normalized distribution a requirement names, or nothing for a direct reference.
fn requirement_name(requirement: &str) -> Option<String> {
    let requirement = requirement.trim();
    let end = requirement
        .find(|character: char| {
            !(character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'))
        })
        .unwrap_or(requirement.len());
    let (name, rest) = requirement.split_at(end);
    let rest = rest.trim_start();
    let rest = match rest.strip_prefix('[') {
        Some(extras) => extras.split_once(']')?.1.trim_start(),
        None => rest,
    };
    (!name.is_empty() && !rest.starts_with('@')).then(|| normalized_distribution(name))
}

/// Lowercase with each run of `-`, `_`, and `.` written as one `-`.
fn normalized_distribution(name: &str) -> String {
    let mut normalized = String::with_capacity(name.len());
    let mut separated = false;
    for character in name.chars() {
        if matches!(character, '-' | '_' | '.') {
            separated = true;
            continue;
        }
        if separated && !normalized.is_empty() {
            normalized.push('-');
        }
        separated = false;
        normalized.push(character.to_ascii_lowercase());
    }
    normalized
}

/// A Rust path without its generic arguments, which select no other declaration.
fn without_generic_arguments(text: &str, work: &mut Work) -> Option<String> {
    let mut path = String::with_capacity(text.len());
    let mut depth = 0usize;
    for character in text.chars() {
        work.charge();
        match character {
            '<' => depth = depth.checked_add(1)?,
            '>' => depth = depth.checked_sub(1)?,
            _ if depth == 0 => path.push(character),
            _ => {}
        }
    }
    (depth == 0).then(|| path.replace("::::", "::"))
}

fn identifier_path(text: &str, separator: &str, work: &mut Work) -> Option<Vec<String>> {
    let mut path = Vec::new();
    for part in text.split(separator) {
        work.charge();
        let part = part.trim();
        let mut characters = part.chars();
        if !characters
            .next()
            .is_some_and(|character| character.is_alphabetic() || matches!(character, '_' | '$'))
            || !characters
                .all(|character| character.is_alphanumeric() || matches!(character, '_' | '$'))
        {
            return None;
        }
        path.push(part.to_owned());
    }
    Some(path)
}

impl<'source> Index<'source> {
    /// The dependency or standard-library callee one unresolved call spells.
    pub(super) fn external_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<ExternalTarget> {
        if file.blocked(call.range.start) {
            return None;
        }
        let position = call.range.start;
        match file.language {
            Some(ShippedLanguage::Rust) => match call.callee {
                StaticCallee::Direct | StaticCallee::Qualified => {
                    self.external_rust(file, call.callee_range, position, ReferenceRole::Call, work)
                }
                _ => None,
            },
            Some(ShippedLanguage::Python) => {
                // A plain string literal always has the builtin type, even in
                // a scope with a different binding for the name str.
                if let StaticCallee::Member { receiver, member } = call.callee
                    && matches!(
                        file.text(receiver)?.as_bytes(),
                        [b'\'', .., b'\''] | [b'"', .., b'"']
                    )
                    && let method @ ("join" | "format") = file.text(member)?
                {
                    let path = SymbolPath::declaration(
                        vec![PythonModule::Builtins.as_str().to_owned()],
                        vec![
                            rift_syntax::PythonBuiltin::Str.as_str().to_owned(),
                            method.to_owned(),
                        ],
                    );
                    return self.python_target(file, &path);
                }
                self.external_python(file, file.text(call.callee_range)?, position, work)
            }
            Some(language) if language.is_ecmascript() => {
                self.external_javascript(file, file.text(call.callee_range)?, position, work)
            }
            _ => None,
        }
    }

    /// The dependency or standard-library declaration one unresolved import names.
    pub(super) fn external_import(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<ExternalTarget> {
        let blocked = file.blocked(binding.name.start);
        let written_wildcard = matches!(
            binding.kind,
            StaticBindingKind::PythonImport { export: None, .. }
        ) && file
            .text(binding.name)
            .is_some_and(|text| PythonKeyword::Star.matches(text));
        if blocked && (!written_wildcard) {
            return None;
        }
        match binding.kind {
            StaticBindingKind::RustUse { path } => {
                let parts = self.rust().spelled_use(file, path, work)?;
                self.rust_external_path(file, &parts, ReferenceRole::Import, work)
            }
            StaticBindingKind::PythonImport { .. } | StaticBindingKind::PythonModule { .. } => {
                let path = python_binding_path(file, binding, work)?;
                self.python_target(file, &path)
            }
            StaticBindingKind::JavaScriptImport { .. }
            | StaticBindingKind::JavaScriptRequire { .. } => {
                let import = self.javascript_binding_path(file, binding, work)?;
                self.javascript_import_target(file, import, &[], import_kind(binding), work)
            }
            _ => None,
        }
    }

    /// The dependency or standard-library path one unresolved `use` leaf or glob spells.
    fn external_use(
        &self,
        file: &File<'source>,
        path: ByteRange,
        work: &mut Work,
    ) -> Option<ExternalTarget> {
        if file.blocked(path.start) {
            return None;
        }
        let parts = self.rust().spelled_use(file, path, work)?;
        self.rust_external_path(file, &parts, ReferenceRole::Import, work)
    }

    /// The identity of one absolute Python path whose root no selected source declares.
    fn python_target(&self, file: &File<'source>, path: &SymbolPath) -> Option<ExternalTarget> {
        let module = python_os_path(path);
        let path = module.as_ref().unwrap_or(path);
        let root = path.module().first()?;
        if self.python.declares_root(root) {
            return None;
        }
        // In a from-import the exported name can itself be an installed
        // package. Keep the written address, including its declaration boundary.
        let end = path.module().len() + usize::from(!path.declarations().is_empty());
        let owner = self
            .owners
            .python(file.document.path.as_str(), &path.as_components()[..end])?;
        self.owners
            .identity(owner, file.document.facts.language(), path)
    }

    /// The dependency or standard-library type one unresolved heritage or type use spells.
    pub(super) fn external_type(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<ExternalTarget> {
        if file.blocked(range.start) {
            return None;
        }
        match file.language {
            Some(ShippedLanguage::Rust) => {
                self.external_rust(file, range, range.start, ReferenceRole::Type, work)
            }
            Some(ShippedLanguage::Python) => {
                self.external_python(file, file.text(range)?, range.start, work)
            }
            Some(language) if language.is_ecmascript() => {
                self.external_javascript(file, file.text(range)?, range.start, work)
            }
            _ => None,
        }
    }

    pub(super) fn external_rust(
        &self,
        file: &File<'source>,
        range: ByteRange,
        position: u64,
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<ExternalTarget> {
        if super::rust::replaced_item_use(file, range) {
            return None;
        }
        let text = file.text(range)?;
        let text = without_generic_arguments(text, work)?;
        let parts =
            self.rust()
                .spelled_path(file, position, &text, role != ReferenceRole::Type, work)?;
        self.rust_external_path(file, &parts, role, work)
    }

    pub(super) fn rust_external_path(
        &self,
        file: &File<'source>,
        parts: &[String],
        role: ReferenceRole,
        work: &mut Work,
    ) -> Option<ExternalTarget> {
        let (owner, mut spelled) = self.owners.rust(file, parts)?;
        let mut prelude = false;
        if owner == StandardLibrary::Rust.symbol_namespace()
            && let Some(path) = prelude_definition(&spelled)
        {
            spelled = path;
            prelude = true;
        }
        self.owners.rust_identity(
            owner,
            file.document.facts.language(),
            spelled,
            prelude,
            role,
            work,
        )
    }

    fn external_python(
        &self,
        file: &File<'source>,
        text: &str,
        position: u64,
        work: &mut Work,
    ) -> Option<ExternalTarget> {
        let parts = identifier_path(text, ".", work)?;
        let (head, tail) = parts.split_first()?;
        let mut file = file;
        let mut position = position;
        let mut visited = std::collections::BTreeSet::new();
        let mut scratch = crate::resolution_budget::Scratch::new();
        let binding = loop {
            scratch.reserve(
                3 * size_of::<(&str, u64)>(),
                file.document.path.as_str(),
                head,
            )?;
            if file.javascript_reassigned(head, None)
                || !visited.insert((file.document.path.as_str(), position))
            {
                return None;
            }
            match self.python_read(file, head, position, work) {
                Read::Binding(binding) => break Binding::Found(binding),
                Read::Missing => break Binding::Missing,
                Read::Blocked => break Binding::Blocked,
                Read::Star(module) => {
                    file = self.files.get(module.document.path.as_str())?;
                    position = file.python_star_read(head)?;
                }
            }
        };
        let (namespace, declarations) = match binding {
            Binding::Found(binding) => match binding.kind {
                StaticBindingKind::PythonImport { module, export } => {
                    let mut namespace = identifier_path(file.text(module)?, ".", work)?;
                    let declarations = if let Some(export) = export {
                        let name = file.text(export)?;
                        let mut authored = namespace.iter().map(String::as_str).collect::<Vec<_>>();
                        authored.push(name);
                        if !tail.is_empty()
                            && python_imports_module(file, binding, &authored, position, work)
                        {
                            namespace.push(name.to_owned());
                            tail.to_vec()
                        } else {
                            std::iter::once(name.to_owned())
                                .chain(tail.iter().cloned())
                                .collect()
                        }
                    } else {
                        let (name, module) = parts.split_last()?;
                        if tail.len() != 1 {
                            let authored = module.iter().map(String::as_str).collect::<Vec<_>>();
                            if namespace.len() != 1
                                || namespace.first() != Some(head)
                                || !python_imports_module(file, binding, &authored, position, work)
                            {
                                let path = python_standard_member(&namespace, tail)?;
                                return self.python_target(file, &path);
                            }
                            namespace = module.to_vec();
                        }
                        vec![name.clone()]
                    };
                    (namespace, declarations)
                }
                StaticBindingKind::PythonModule { .. } => {
                    let (name, module) = parts.split_last()?;
                    let authored = module.iter().map(String::as_str).collect::<Vec<_>>();
                    if !python_imports_module(file, binding, &authored, position, work) {
                        let path = python_standard_member(std::slice::from_ref(head), tail)?;
                        return self.python_target(file, &path);
                    }
                    (module.to_vec(), vec![name.clone()])
                }
                _ => return None,
            },
            Binding::Missing
                if names::PYTHON_BUILTINS.binary_search(&head.as_str()).is_ok()
                    && file.qualified_target(head).is_none() =>
            {
                (vec![PythonModule::Builtins.as_str().to_owned()], parts)
            }
            Binding::Missing => return None,
            Binding::Blocked => {
                let path = python_repeated_import(file, head, position, work)?;
                if path.declarations().is_empty() && tail.len() != 1 {
                    let path = python_standard_member(path.module(), tail)?;
                    return self.python_target(file, &path);
                }
                let declarations = path.declarations().iter().chain(tail).cloned().collect();
                return self.python_target(file, &path.with_declarations(declarations));
            }
        };
        self.python_target(file, &SymbolPath::declaration(namespace, declarations))
    }

    fn external_javascript(
        &self,
        file: &File<'source>,
        text: &str,
        position: u64,
        work: &mut Work,
    ) -> Option<ExternalTarget> {
        let parts = identifier_path(text, ".", work)?;
        let (head, tail) = parts.split_first()?;
        if file.javascript_reassigned(head, tail.first().map(String::as_str)) {
            return None;
        }
        // A type a documentation comment imports names no value.
        let value = |kind| {
            !matches!(
                kind,
                StaticBindingKind::JavaScriptTypeImport { .. }
                    | StaticBindingKind::JavaScriptTypeDeclaration
            )
        };
        let Binding::Found(binding) = file.binding(head, position, value, work) else {
            return None;
        };
        self.javascript_import_target(
            file,
            self.javascript_binding_path(file, binding, work)?,
            tail,
            import_kind(binding),
            work,
        )
    }

    /// Resolves a written type through its nearest import binding.
    ///
    /// A dependency specifier with no established type keeps its unresolved coverage.
    pub(super) fn external_javascript_type_use(
        &self,
        file: &File<'source>,
        range: ByteRange,
        work: &mut Work,
    ) -> Option<ExternalTypeUse> {
        let parts = identifier_path(file.text(range)?, ".", work)?;
        let (head, tail) = parts.split_first()?;
        let binding = super::javascript::js_binding(
            file,
            &self.javascript,
            head,
            range.start,
            ReferenceRole::Type,
            work,
        )?;
        if file.javascript_reassigned(head, tail.first().map(String::as_str)) {
            return None;
        }
        let import @ (specifier, _) = match binding.kind {
            StaticBindingKind::JavaScriptTypeDeclaration if tail.is_empty() => {
                return Some(ExternalTypeUse::Declared);
            }
            StaticBindingKind::JavaScriptTypeImport { module, export } => {
                (file.text(module)?, Some(file.text(export)?))
            }
            StaticBindingKind::JavaScriptImport { .. }
            | StaticBindingKind::JavaScriptEdgeNamespace { .. }
            | StaticBindingKind::JavaScriptRequire { .. } => {
                self.javascript_binding_path(file, binding, work)?
            }
            _ => return None,
        };
        if import.1.is_none() && tail.is_empty() {
            return None;
        }
        if !dependency_specifier(specifier) || specifier.ends_with('/') {
            return None;
        }
        if super::javascript_exports::mapped_file(&self.files, &self.javascript, file, specifier)
            .is_some()
        {
            return None;
        }
        let occurrence = self
            .javascript_import_target(file, import, tail, ImportKind::Type, work)
            .and_then(|target| {
                self.external_occurrence(file, range, range, ReferenceRole::Type, target, work)
            });
        Some(match occurrence {
            Some(occurrence) => ExternalTypeUse::Found(Box::new(occurrence)),
            None => ExternalTypeUse::Missing,
        })
    }

    /// The module one specifier names in a dependency or the standard library.
    fn javascript_module_target(
        &self,
        file: &File<'source>,
        specifier: &str,
        kind: ImportKind,
        work: &mut Work,
    ) -> Option<ExternalTarget> {
        self.javascript_import_target(file, (specifier, None), &[], kind, work)
    }

    fn javascript_import_target(
        &self,
        file: &File<'source>,
        (specifier, export): (&str, Option<&str>),
        tail: &[String],
        kind: ImportKind,
        work: &mut Work,
    ) -> Option<ExternalTarget> {
        if super::javascript_exports::mapped_file(&self.files, &self.javascript, file, specifier)
            .is_some()
        {
            return None;
        }
        let (owner, mut module) = self
            .owners
            .javascript(file.document.path.as_str(), specifier)?;
        let mut declarations = export
            .map(str::to_owned)
            .into_iter()
            .chain(tail.iter().cloned())
            .collect::<Vec<_>>();
        let name = match &owner {
            SymbolNamespace::Runtime { runtime } if runtime == BUN_RUNTIME => {
                ShippedLanguage::JavaScript.name()
            }
            SymbolNamespace::Runtime { runtime } => {
                // Node's namespace default names module.exports. For events this
                // is the very constructor exported under its own name.
                let default = declarations
                    .first()
                    .is_some_and(|name| EcmaScriptKeyword::Default.matches(name));
                if default {
                    declarations.remove(0);
                    if (kind == ImportKind::Require && export.is_none())
                        || declarations
                            .first()
                            .is_some_and(|name| EcmaScriptKeyword::Default.matches(name))
                    {
                        return None;
                    }
                }
                if module == "events" && default && declarations.is_empty() {
                    declarations.push("EventEmitter".to_owned());
                }
                module = node_path(&module, &mut declarations).to_owned();
                StandardLibrary::from_symbol_runtime(runtime)?.symbol_language()
            }
            SymbolNamespace::Package { manager, .. } if manager == "npm" => {
                let from = file.document.path.as_str();
                let reader = kind.reader(
                    &self.javascript,
                    from,
                    file.language.is_some_and(ShippedLanguage::is_typescript),
                )?;
                record_package(|| PackageQuestion::Installed {
                    directory: from.into(),
                    specifier: specifier.into(),
                    reader,
                });
                self.owners.packages.npm.answer(
                    &self.javascript.context(),
                    from,
                    specifier,
                    reader,
                    work,
                    self.owners.cancellation,
                )?;
                ShippedLanguage::JavaScript.name()
            }
            _ => return None,
        };
        let path = SymbolPath::module_specifier(&module, declarations);
        if let Some(target) =
            self.owners
                .npm_target(file.document.path.as_str(), specifier, &owner, &path, work)
        {
            return Some(target);
        }
        let language = Language {
            name: name.to_owned(),
            dialect: None,
        };
        self.owners.identity(owner, &language, &path)
    }

    /// Module specifier and exported name one import binding spells.
    fn javascript_binding_path(
        &self,
        file: &File<'source>,
        binding: &StaticBinding,
        work: &mut Work,
    ) -> Option<(&'source str, Option<&'source str>)> {
        match binding.kind {
            StaticBindingKind::JavaScriptImport { module, export } => Some((
                file.text(module)?,
                Some(match export {
                    Some(export) => file.text(export)?,
                    None => EcmaScriptKeyword::Default.as_str(),
                }),
            )),
            StaticBindingKind::JavaScriptEdgeNamespace { module } => {
                Some((file.text(module)?, None))
            }
            StaticBindingKind::JavaScriptRequire {
                module,
                export,
                require,
            } if self.builtin_require(file, require.start, work) => Some((
                file.text(module)?,
                match export {
                    Some(export) => Some(file.text(export)?),
                    None if matches!(file.text(module)?, "events" | "node:events") => {
                        Some(EcmaScriptKeyword::Default.as_str())
                    }
                    None => None,
                },
            )),
            _ => None,
        }
    }
}

fn import_kind(binding: &StaticBinding) -> ImportKind {
    match binding.kind {
        StaticBindingKind::JavaScriptRequire { .. } => ImportKind::Require,
        _ => ImportKind::Static,
    }
}

/// Absolute namespace and optional exported name one Python import spells.
fn python_binding_path(
    file: &File<'_>,
    binding: &StaticBinding,
    work: &mut Work,
) -> Option<SymbolPath> {
    let (module, export) = match binding.kind {
        StaticBindingKind::PythonImport { module, export } => (module, export),
        StaticBindingKind::PythonModule { module } => (module, None),
        _ => return None,
    };
    let module = file.text(module)?;
    if module.starts_with('.') {
        return None;
    }
    let namespace = identifier_path(module, ".", work)?;
    let declarations = match export {
        Some(export) => vec![file.text(export)?.to_owned()],
        None => Vec::new(),
    };
    Some(SymbolPath::declaration(namespace, declarations))
}

/// A separate absolute import establishes that the exported name belongs to a module path.
fn python_imports_module(
    file: &File<'_>,
    binding: &StaticBinding,
    module: &[&str],
    position: u64,
    work: &mut Work,
) -> bool {
    let Some((head, end)) = module.first().zip(position.checked_add(1)) else {
        return false;
    };
    let around = ByteRange {
        start: position,
        end,
    };
    for candidate in file.bindings_around(head, around) {
        work.charge();
        if candidate.scope == binding.scope
            && candidate.available_from <= position
            && let StaticBindingKind::PythonModule { module: imported } = candidate.kind
            && let Some(imported) = file.text(imported)
            && imported.split('.').eq(module.iter().copied())
        {
            return true;
        }
    }
    false
}

/// The path that two or more names below one imported standard-library module spell.
///
/// Only a package holds further modules, and there an import must establish them. `import os`
/// binds the module `os.path` itself. Every other name is a member of the imported module, at
/// the address `from os import environ` gives it.
fn python_standard_member(module: &[String], spelled: &[String]) -> Option<SymbolPath> {
    let ([root], [first, members @ ..]) = (module, spelled) else {
        return None;
    };
    if members.is_empty()
        || names::PYTHON_STANDARD_MODULES
            .binary_search(&root.as_str())
            .is_err()
        || names::PYTHON_STANDARD_PACKAGES
            .binary_search(&root.as_str())
            .is_ok()
    {
        return None;
    }
    Some(
        if PythonModule::Os.matches(root) && PythonModule::Path.matches(first) {
            SymbolPath::declaration(vec![root.clone(), first.clone()], members.to_vec())
        } else {
            SymbolPath::declaration(module.to_vec(), spelled.to_vec())
        },
    )
}

/// The path of the module `os.path`, or of a member of it, that a name of `os` spells.
///
/// `os` is no package and binds this one module as a name, so `import os` and `from os import
/// path` reach the symbols that `import os.path` reaches.
fn python_os_path(path: &SymbolPath) -> Option<SymbolPath> {
    let ([root], [name, members @ ..]) = (path.module(), path.declarations()) else {
        return None;
    };
    (PythonModule::Os.matches(root) && PythonModule::Path.matches(name))
        .then(|| SymbolPath::declaration(vec![root.clone(), name.clone()], members.to_vec()))
}

/// Path every import of one Python name spells in the innermost scope that binds it, or
/// nothing when the bindings differ or one is no import.
fn python_repeated_import(
    file: &File<'_>,
    name: &str,
    position: u64,
    work: &mut Work,
) -> Option<SymbolPath> {
    let mut bindings = Vec::new();
    file.innermost_bindings(
        name,
        position,
        work,
        |_| true,
        |binding, first| {
            if first {
                bindings.clear();
            }
            bindings.push(binding);
        },
    );
    let mut spelled: Option<SymbolPath> = None;
    for binding in bindings {
        if binding.available_from > position {
            return None;
        }
        let path = python_binding_path(file, binding, work)?;
        if spelled.as_ref().is_some_and(|known| *known != path) {
            return None;
        }
        spelled = Some(path);
    }
    spelled
}

/// Replaces spelled Rust identities with the defining identities admitted dependency
/// publications declare.
pub(super) fn admit_declared(
    owners: &Owners<'_>,
    occurrences: &mut OccurrenceRows<ExternalOccurrence>,
) {
    if owners.dependencies.is_empty() {
        return;
    }
    let mut work = 0usize;
    let names_dependency =
        |row: &ExternalOccurrence| owners.dependencies.contains_key(&row.target_owner);
    occurrences.change(names_dependency, |occurrence| {
        let publications = &owners.dependencies[&occurrence.target_owner];
        let identity = &occurrence.target;
        let usage = DependencyUse::for_role(occurrence.role);
        let Some(path) = usage.source_path(identity) else {
            return;
        };
        let Some(tail) = path.get(1..) else { return };
        if let Witness::Found(row) =
            publications.lookup(tail, &identity.language(), usage, &mut work)
        {
            occurrence.target_binding.clone_from(&row.binding);
            occurrence.target_revision = row
                .revision
                .answers_for(&occurrence.target_owner)
                .then(|| row.revision.clone());
            occurrence.target.clone_from(&row.defining);
            occurrence.declared = true;
        }
    });
}

#[test]
fn installed_answers_ignore_unselected_keys_and_meter_patterns() {
    use crate::analyzer::module::typescript::{ConfiguredConditions, Loader};
    let answer = |text: &str, loader| {
        let entry = InstalledEntry {
            package: None,
            main: String::new(),
            exports: Some(PackageRoutes::stated_exports(text)),
        };
        let mut work = Work::new();
        let answer = entry.select(
            "tools/a",
            ModuleReader::Node(loader),
            ConfiguredConditions::Known(&[]),
            &mut work,
            None,
        );
        assert!(work.used >= 2);
        let stopped = std::sync::atomic::AtomicBool::new(true);
        assert!(
            entry
                .select(
                    "tools/a",
                    ModuleReader::Node(loader),
                    ConfiguredConditions::Known(&[]),
                    &mut work,
                    Some(&stopped)
                )
                .is_none()
        );
        answer
    };
    let before = r#"{"exports":{"./tools/*":{"import":"./*.mts","require":"./*.cjs"}}}"#;
    let after = r#"{"exports":{"./unrelated":"./unused.js","./tools/*":{"import":"./*.mts","require":null}}}"#;
    assert_eq!(
        answer(before, Loader::Module),
        Some(("a.mts".to_owned(), "typescript"))
    );
    assert_eq!(
        answer(before, Loader::Module),
        answer(after, Loader::Module)
    );
    assert_eq!(
        answer(before, Loader::CommonJs),
        Some(("a.cjs".to_owned(), "javascript"))
    );
    assert_eq!(answer(after, Loader::CommonJs), None);
}

#[test]
fn rust_publications_memoize_both_hits_and_misses() {
    crate::input::with_dependency_fixture(|dependency, input| {
        let mut publications = Publications::default();
        publications.entries.push(dependency);
        for (name, found) in [("Serialize", true), ("Absent", false)] {
            let tail = [name.to_owned()];
            let mut spent = 0;
            let answer =
                publications.lookup(&tail, input.language(), DependencyUse::Type, &mut spent);
            assert_eq!(matches!(answer, Witness::Found(_)), found);
            assert!(spent > 0);
            let mut repeated = 0;
            let again =
                publications.lookup(&tail, input.language(), DependencyUse::Type, &mut repeated);
            assert_eq!(matches!(again, Witness::Found(_)), found);
            assert_eq!(repeated, 0);
        }
    });
}
