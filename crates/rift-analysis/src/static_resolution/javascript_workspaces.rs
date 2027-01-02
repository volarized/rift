//! The packages a project's own manifests state, and where a specifier of one leads.

use std::collections::BTreeMap;
use std::path::Path;

use ignore::overrides::Override;
use rift_core::ProjectPath;

use super::Work;
use super::external::is_node_module;
use crate::ModulePlacementInput;
use crate::analyzer::module::typescript::{
    ConfiguredConditions, Manifest, ModuleReader, ModuleType, NPM_LOCK, PACKAGE_MANIFEST,
    PackageFileField, PackageFileFields, PackageRoutes, folder_path,
};

mod ranges;
mod types_versions;

/// The newest supported compiler rules when no project compiler is installed or pinned.
const NEWEST_COMPILER: &str = "6.0.3";

/// What one manifest states of its package.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct Package {
    name: String,
    version: Option<String>,
    /// The files a consumer reaches, when the manifest writes `exports`.
    exports: Option<PackageRoutes>,
    entry: PackageEntry,
}

/// The entry of a package without `exports`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(super) struct PackageEntry {
    /// The file `typings`, else `types` names.
    pub(super) types: Option<String>,
    pub(super) main: Option<String>,
    /// Whether the files of the package are ECMAScript modules.
    pub(super) is_module: bool,
    /// Whether the compiler version decides which file a path names.
    versions: types_versions::Versions,
}

/// Where a package specifier leads by the manifest of its package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PackagePlace<'context> {
    Redirected {
        paths: Vec<String>,
    },
    Exported {
        /// The file `exports` gives the consumer.
        path: ProjectPath,
        /// Where the specifier leads for a consumer that does not read `exports`. Written
        /// where the compiler options do not say whether the consumer reads them.
        unread: Option<Box<Self>>,
    },
    /// The folder of a package without `exports`.
    Folder {
        directory: &'context str,
        entry: &'context PackageEntry,
    },
    /// A path below the folder of a package without `exports`.
    Below {
        path: String,
    },
}

/// The program that installs the packages of the project. It decides which dependencies it
/// links to a package of the workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PackageManager {
    Npm,
    Yarn,
    Bun,
    /// pnpm, and whether it links a package whose version fits a plain range.
    Pnpm {
        links_ranges: bool,
    },
}

impl PackageManager {
    /// The first pnpm version that links only what `workspace:` asks for.
    const PNPM_WITHOUT_RANGES: u64 = 9;

    /// The manager `packageManager` names, such as `pnpm@9.1.0`.
    fn stated(manifest: &Manifest) -> Option<Self> {
        let written = manifest.get("packageManager")?.as_str()?;
        let (name, version) = written.split_once('@').unwrap_or((written, ""));
        Some(match name {
            "npm" => Self::Npm,
            "yarn" => Self::Yarn,
            "bun" => Self::Bun,
            "pnpm" => {
                let major = version
                    .split('.')
                    .next()
                    .and_then(|major| major.parse::<u64>().ok());
                Self::Pnpm {
                    links_ranges: major.is_some_and(|major| major < Self::PNPM_WITHOUT_RANGES),
                }
            }
            _ => return None,
        })
    }
}

/// The packages of the workspace, as its root states them.
pub(super) struct WorkspaceRules {
    manager: Option<PackageManager>,
    /// The folders of the packages by the root manifest and by the file of pnpm.
    folders: Vec<Override>,
}

impl WorkspaceRules {
    pub(super) fn captured(input: &ModulePlacementInput<'_>) -> Option<Self> {
        if !input.namespace().is_local() {
            return None;
        }
        let captured = |name: &str| {
            let mut sources = input.files().iter().chain(input.context_sources());
            sources.find(|source| source.path().as_str() == name)
        };
        let root = |name: &str| {
            captured(name).filter(|source| source.text().len() <= input.syntax().source_bytes_max())
        };
        let manifest = root(PACKAGE_MANIFEST)?;
        let pnpm = root(rift_dependency::PNPM_WORKSPACE_FILE_NAME)
            .map(|source| rift_dependency::pnpm_workspace(source.text()));
        let directory = Path::new("");
        let folders = [
            rift_dependency::node_workspace_globs(directory, manifest.text().as_bytes()),
            pnpm.as_ref().and_then(|pnpm| {
                rift_dependency::workspace_globs(directory, &pnpm.packages).ok()?
            }),
        ];
        let stated = serde_json::from_str::<Manifest>(manifest.text())
            .ok()
            .and_then(|manifest| PackageManager::stated(&manifest));
        let manager = match (stated, &pnpm) {
            (Some(PackageManager::Pnpm { links_ranges }), Some(pnpm)) => {
                Some(PackageManager::Pnpm {
                    links_ranges: pnpm.links_ranges.unwrap_or(links_ranges),
                })
            }
            (None, Some(pnpm)) => Some(PackageManager::Pnpm {
                links_ranges: pnpm.links_ranges.unwrap_or(false),
            }),
            (None, None) if captured(NPM_LOCK).is_some() => Some(PackageManager::Npm),
            (stated, _) => stated,
        };
        Some(Self {
            manager,
            folders: folders.into_iter().flatten().collect(),
        })
    }

    /// Whether the workspace holds the package in `directory`. The root is part of one.
    pub(super) fn holds(&self, directory: &str) -> bool {
        !self.folders.is_empty()
            && (directory.is_empty()
                || self
                    .folders
                    .iter()
                    .any(|folders| folders.matched(directory, true).is_whitelist()))
    }

    /// Whether the manager links the package of version `version` for the range `range`.
    fn links(&self, version: Option<&str>, range: &str) -> bool {
        if matches!(
            self.manager,
            Some(PackageManager::Pnpm {
                links_ranges: false
            })
        ) {
            return false;
        }
        // For npm any package fits this range, also a prerelease and one without a version.
        let is_any = matches!(range.trim(), "" | "*");
        (is_any && self.manager == Some(PackageManager::Npm))
            || version.is_some_and(|version| ranges::satisfies(version, range))
    }
}

/// What a manifest writes for one dependency, as far as it can name a package of the project.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Selector {
    /// The workspace package of this name, whatever its version is.
    Workspace,
    /// The workspace package of this name when its version fits the range.
    WorkspaceRange(String),
    /// The workspace package of this name when its version fits, else a published package.
    Range(String),
    /// The package in this folder.
    Folder(String),
}

impl Selector {
    /// Before a range, one of these signs or a folder: a package of the workspace.
    const WORKSPACE: &'static str = "workspace:";
    /// Before a folder.
    const FOLDER: [&'static str; 3] = ["file:", "link:", "portal:"];

    fn parse(directory: &str, written: &str) -> Option<Self> {
        let is_path = |text: &str| text.starts_with("./") || text.starts_with("../");
        if let Some(range) = written.strip_prefix(Self::WORKSPACE) {
            return Some(match range {
                "*" | "^" | "~" => Self::Workspace,
                path if is_path(path) => Self::Folder(folder_path(directory, path)?),
                range => Self::WorkspaceRange(range.to_owned()),
            });
        }
        let folder = Self::FOLDER
            .iter()
            .find_map(|prefix| written.strip_prefix(prefix))
            .or_else(|| is_path(written).then_some(written));
        Some(match folder {
            Some(folder) => Self::Folder(folder_path(directory, folder)?),
            None => Self::Range(written.to_owned()),
        })
    }
}

/// The installed compiler and exact dependency pin visible at one package folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
struct Compiler {
    installed: Option<String>,
    pinned: Option<String>,
}

/// The packages of the project while its manifests are read.
#[derive(Default)]
pub(super) struct PackageManifests {
    rules: Option<WorkspaceRules>,
    compilers: BTreeMap<String, Compiler>,
    packages: BTreeMap<String, Package>,
    /// What each manifest writes for its dependencies, in every section that names one.
    written: BTreeMap<String, BTreeMap<String, Vec<Option<Selector>>>>,
}

impl PackageManifests {
    pub(super) fn new(input: &ModulePlacementInput<'_>) -> Self {
        Self {
            rules: WorkspaceRules::captured(input),
            ..Self::default()
        }
    }

    /// Reads the package of `directory` and what it depends on.
    pub(super) fn record(
        &mut self,
        directory: &str,
        source: &str,
        manifest: &Manifest,
        work: &mut Work,
    ) {
        if self.written.contains_key(directory) {
            return;
        }
        let text = |field: &str| {
            let value = manifest.get(field).and_then(serde_json::Value::as_str);
            value.map(str::to_owned)
        };
        let installed = directory
            .strip_suffix("node_modules/typescript")
            .and_then(|owner| Some((owner.trim_end_matches('/'), text("version")?)));
        let pinned = ["devDependencies", "dependencies"]
            .into_iter()
            .find_map(|section| {
                let version = manifest.get(section)?.get("typescript")?.as_str()?;
                let version = version.strip_prefix('=').unwrap_or(version);
                semver::Version::parse(version)
                    .ok()
                    .map(|_| (directory, version.to_owned()))
            });
        if let Some((owner, version)) = installed {
            if semver::Version::parse(&version).is_ok() {
                self.compilers
                    .entry(owner.to_owned())
                    .or_default()
                    .installed = Some(version);
            }
        } else if let Some((owner, version)) = pinned {
            self.compilers.entry(owner.to_owned()).or_default().pinned = Some(version);
        }
        if let Some(name) = text("name") {
            // Node and TypeScript read `null` as no `exports`.
            let has_exports = manifest
                .get("exports")
                .is_some_and(|exports| !exports.is_null());
            let package = Package {
                name,
                version: text("version"),
                exports: has_exports.then(|| PackageRoutes::stated_exports(source)),
                entry: PackageEntry {
                    types: manifest.declared_types().map(str::to_owned),
                    main: manifest.path(PackageFileField::Main).map(str::to_owned),
                    is_module: manifest.module_type == Some(ModuleType::Module),
                    versions: types_versions::read(source),
                },
            };
            self.packages.insert(directory.to_owned(), package);
        }
        let mut written = BTreeMap::<String, Vec<_>>::new();
        for section in ["dependencies", "devDependencies", "optionalDependencies"] {
            let dependencies = manifest.get(section).and_then(serde_json::Value::as_object);
            for (name, selector) in dependencies.into_iter().flatten() {
                work.charge();
                let selector = selector
                    .as_str()
                    .and_then(|selector| Selector::parse(directory, selector));
                written.entry(name.clone()).or_default().push(selector);
            }
        }
        self.written.insert(directory.to_owned(), written);
    }

    /// The packages, each with those of the project it depends on.
    pub(super) fn linked(self) -> WorkspacePackages {
        let Self {
            rules,
            compilers,
            packages,
            written,
        } = self;
        let holds = |directory: &str| rules.as_ref().is_some_and(|rules| rules.holds(directory));
        // A name that several packages have leads to none of them.
        let mut members = BTreeMap::<&str, Option<&str>>::new();
        for (directory, package) in packages.iter().filter(|(directory, _)| holds(directory)) {
            members
                .entry(&package.name)
                .and_modify(|folder| *folder = None)
                .or_insert(Some(directory.as_str()));
        }
        let folder = |owner: &str, name: &str, selector: &Selector| {
            if let Selector::Folder(folder) = selector {
                return packages.contains_key(folder).then(|| folder.clone());
            }
            let rules = rules.as_ref().filter(|rules| rules.holds(owner))?;
            let directory = (*members.get(name)?)?;
            let version = packages.get(directory)?.version.as_deref();
            let is_linked = match selector {
                Selector::Workspace | Selector::Folder(_) => true,
                Selector::WorkspaceRange(range) => {
                    version.is_some_and(|version| ranges::satisfies(version, range))
                }
                Selector::Range(range) => rules.links(version, range),
            };
            is_linked.then(|| directory.to_owned())
        };
        let mut links = BTreeMap::new();
        for (owner, dependencies) in &written {
            let named = dependencies.iter().filter_map(|(name, selectors)| {
                let mut folders = selectors
                    .iter()
                    .map(|selector| folder(owner, name, selector.as_ref()?));
                let first = folders.next()??;
                folders
                    .all(|folder| folder.as_ref() == Some(&first))
                    .then(|| (name.clone(), first))
            });
            let named = named.collect::<BTreeMap<_, _>>();
            if !named.is_empty() {
                links.insert(owner.clone(), named);
            }
        }
        WorkspacePackages {
            compilers,
            packages,
            links,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct WorkspacePackages {
    compilers: BTreeMap<String, Compiler>,
    /// The named package of each folder with a manifest.
    packages: BTreeMap<String, Package>,
    /// The folders of the packages of the project that each one depends on, by the names it
    /// writes for them.
    links: BTreeMap<String, BTreeMap<String, String>>,
}

impl WorkspacePackages {
    pub(super) fn witness(&self) -> impl serde::Serialize + '_ {
        (&self.packages, &self.links, &self.compilers)
    }

    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        use rift_protocol::retained_map_material;
        let (packages, tracker) =
            retained_map_material(&self.packages, tracker, |package, tracker| {
                let (name, tracker) = package.name.get_heap_size_with_tracker(tracker);
                let (version, tracker) = package.version.get_heap_size_with_tracker(tracker);
                let (types, tracker) = package.entry.types.get_heap_size_with_tracker(tracker);
                let (main, tracker) = package.entry.main.get_heap_size_with_tracker(tracker);
                let (exports, tracker) = match &package.exports {
                    Some(exports) => exports.retained_size(tracker),
                    None => (0, tracker),
                };
                let bytes = name
                    .saturating_add(version)
                    .saturating_add(types)
                    .saturating_add(main)
                    .saturating_add(exports)
                    .saturating_add(package.entry.versions.bytes());
                (bytes, tracker)
            });
        let (links, tracker) = retained_map_material(&self.links, tracker, |links, tracker| {
            retained_map_material(links, tracker, |folder, tracker| {
                folder.get_heap_size_with_tracker(tracker)
            })
        });
        let (compilers, tracker) =
            retained_map_material(&self.compilers, tracker, |compiler, tracker| {
                let (installed, tracker) = compiler.installed.get_heap_size_with_tracker(tracker);
                let (pinned, tracker) = compiler.pinned.get_heap_size_with_tracker(tracker);
                (installed.saturating_add(pinned), tracker)
            });
        (
            packages.saturating_add(links).saturating_add(compilers),
            tracker,
        )
    }

    /// Where `specifier` leads from the files of the manifest in `owner`: into the package
    /// itself when it writes `exports`, else into the workspace package it depends on.
    pub(super) fn place<'context>(
        &'context self,
        owner: &str,
        specifier: &str,
        reader: ModuleReader,
        added: ConfiguredConditions<'_>,
        work: &mut Work,
    ) -> Option<PackagePlace<'context>> {
        let (name, subpath) = package_name(specifier)?;
        // Node takes its own module before any package.
        if is_node_module(specifier) {
            return None;
        }
        let exports = |package: &'context Package| {
            let is_read = reader != ModuleReader::Folders;
            package.exports.as_ref().filter(|_| is_read)
        };
        let own = self
            .packages
            .get_key_value(owner)
            .filter(|(_, package)| package.name == name && exports(package).is_some());
        let is_own = own.is_some();
        let (directory, package) = match own {
            Some(own) => own,
            None => self.dependency(owner, name)?,
        };
        let unexported = || {
            let fallback = Self::unexported(directory, package, subpath)?;
            if !reader.language().is_typescript() {
                return Some(fallback);
            }
            let version = self.compiler(owner);
            let name = if subpath.is_empty() {
                package
                    .entry
                    .types
                    .as_deref()
                    .or(package.entry.main.as_deref())
                    .unwrap_or("index")
                    .trim_start_matches("./")
            } else {
                subpath
            };
            match package.entry.versions.redirect(version, name) {
                Some(paths) => Some(PackagePlace::Redirected {
                    paths: paths
                        .iter()
                        .filter_map(|path| folder_path(directory, path))
                        .collect(),
                }),
                None => Some(fallback),
            }
        };
        let Some(exports) = exports(package) else {
            return unexported();
        };
        let path = exports.exported(subpath, reader, added, || work.charge())?;
        // TypeScript reads `exports` by default since version 6. An entry without conditions
        // is its file then. Any other target has to be the file of the earlier default too.
        let is_open = matches!(reader, ModuleReader::Unstated(_))
            && !is_own
            && !(subpath.is_empty() && exports.has_unconditional_entry());
        let unread = is_open.then(unexported).flatten();
        Some(PackagePlace::Exported {
            path: ProjectPath::new(folder_path(directory, path.as_str())?).ok()?,
            unread: unread.map(Box::new),
        })
    }

    /// The compiler the project has installed wins over a dependency pin.
    fn compiler(&self, owner: &str) -> &str {
        let installed = super::javascript::directories(owner)
            .find_map(|owner| self.compilers.get(owner)?.installed.as_deref());
        installed
            .or_else(|| {
                super::javascript::directories(owner)
                    .find_map(|owner| self.compilers.get(owner)?.pinned.as_deref())
            })
            .unwrap_or(NEWEST_COMPILER)
    }

    /// The package of the project the manifest in `owner` depends on by `name`, with its folder.
    fn dependency(&self, owner: &str, name: &str) -> Option<(&String, &Package)> {
        let directory = self.links.get(owner)?.get(name)?;
        self.packages.get_key_value(directory)
    }

    /// Where a path of a package leads that is read without `exports`.
    fn unexported<'context>(
        directory: &'context str,
        package: &'context Package,
        subpath: &str,
    ) -> Option<PackagePlace<'context>> {
        if subpath.is_empty() {
            return Some(PackagePlace::Folder {
                directory,
                entry: &package.entry,
            });
        }
        // A path that climbs out of the package or into its dependencies names none of its files.
        subpath
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".." | "node_modules"))
            .then_some(())?;
        Some(PackagePlace::Below {
            path: folder_path(directory, subpath)?,
        })
    }
}

/// The name of the package a specifier starts with, and the path behind it, which is empty for
/// the package itself. `None` for a specifier that names no package.
fn package_name(specifier: &str) -> Option<(&str, &str)> {
    if specifier.is_empty() || specifier.starts_with(['.', '/', '#']) {
        return None;
    }
    let mut ends = specifier.match_indices('/').map(|(at, _)| at);
    let end = if specifier.starts_with('@') {
        ends.next()?;
        ends.next()
    } else {
        ends.next()
    };
    match end {
        // A trailing slash names a folder, which no package entry is.
        Some(end) if end + 1 == specifier.len() => None,
        Some(end) => Some((&specifier[..end], &specifier[end + 1..])),
        None => Some((specifier, "")),
    }
}
