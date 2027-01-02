pub(super) mod cache;
pub(super) mod exports;
pub(super) use exports::prepare as prepare_exports;
pub(crate) use exports::{importable_namespace, python_import_target};

mod inherited;
mod wheel;
pub(super) use wheel::stub_wheel_root;

use crate::ArchiveMemberKind;
use std::collections::{BTreeMap, BTreeSet};

use rift_core::ProjectPath;
use rift_protocol::read::ProjectPath as ObservationPath;
use rift_syntax::{SyntaxLimits, SyntaxSymbol};
use serde::Deserialize;

use super::RequestedPaths;
use crate::{ModulePlacementInput, PackageImportRoot, PackageImportRootOrigin, PackageSource};

const PROJECT_MANIFEST: &str = "pyproject.toml";

pub(crate) fn is_scoped_alias(symbol: &SyntaxSymbol) -> bool {
    symbol.kind == "python_scoped_alias"
}

#[derive(Default, Deserialize)]
struct Metadata {
    #[serde(rename = "build-system")]
    build_system: Option<BuildSystem>,
    tool: Option<Tool>,
    project: Option<Project>,
}

#[derive(Deserialize)]
struct Project {
    dynamic: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct BuildSystem {
    build_backend: String,
    requires: Vec<String>,
    backend_path: Option<Vec<String>>,
}

#[derive(Default, Deserialize)]
struct Tool {
    pdm: Option<Pdm>,
    setuptools: Option<BTreeMap<SetuptoolsKey, toml::Value>>,
}

/// Setuptools options classified by their effect on the captured Python layout.
#[derive(Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "kebab-case")]
enum SetuptoolsKey {
    PyModules,
    Packages,
    PackageDir,
    IncludePackageData,
    ZipSafe,
    LicenseFiles,
    Platforms,
    Provides,
    Obsoletes,
    PackageData,
    ExcludePackageData,
    DataFiles,
    ScriptFiles,
    ExtModules,
    Cmdclass,
    Dynamic,
}

#[derive(Default)]
struct Setuptools {
    py_modules: Option<Vec<String>>,
    packages: Option<Vec<String>>,
    package_dir: Option<BTreeMap<String, String>>,
}

impl Setuptools {
    fn parse(options: BTreeMap<SetuptoolsKey, toml::Value>) -> Option<Self> {
        let mut settings = Self::default();
        for (key, value) in options {
            match key {
                SetuptoolsKey::PyModules => settings.py_modules = Some(value.try_into().ok()?),
                SetuptoolsKey::Packages => settings.packages = Some(value.try_into().ok()?),
                SetuptoolsKey::PackageDir => settings.package_dir = Some(value.try_into().ok()?),
                // These options leave the selected Python module paths unchanged.
                SetuptoolsKey::IncludePackageData | SetuptoolsKey::ZipSafe => {
                    value.as_bool()?;
                }
                SetuptoolsKey::LicenseFiles
                | SetuptoolsKey::Platforms
                | SetuptoolsKey::Provides
                | SetuptoolsKey::Obsoletes => {
                    let _: Vec<String> = value.try_into().ok()?;
                }
                SetuptoolsKey::PackageData
                | SetuptoolsKey::ExcludePackageData
                | SetuptoolsKey::DataFiles
                | SetuptoolsKey::ScriptFiles
                | SetuptoolsKey::ExtModules
                | SetuptoolsKey::Cmdclass
                | SetuptoolsKey::Dynamic => return None,
            }
        }
        // Missing both selections enables automatic discovery, which is not captured here.
        (settings.py_modules.is_some() || settings.packages.is_some()).then_some(settings)
    }
}

#[derive(Default, Deserialize)]
struct Pdm {
    build: Option<Build>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct Build {
    package_dir: Option<String>,
    includes: Option<Vec<String>>,
    excludes: Option<Vec<String>>,
    source_includes: Option<Vec<String>>,
    custom_hook: Option<String>,
    run_setuptools: Option<bool>,
}

struct Config {
    parent: ProjectPath,
    build: Build,
    selection: Option<Selection>,
}

/// Modules and packages a literal Setuptools configuration installs together.
struct Selection {
    py_modules: Vec<String>,
    packages: Vec<String>,
}

enum SelectionWitnessKind {
    File,
    Directory,
}

impl Selection {
    fn import_root(&self, prefix: Option<ProjectPath>) -> Option<PackageImportRoot> {
        PackageImportRoot::setuptools(prefix, self.py_modules.clone(), self.packages.clone()).ok()
    }

    /// Paths whose observed kinds prove the selection under `root`.
    fn witnesses(&self, root: &ProjectPath) -> Option<Vec<(ProjectPath, SelectionWitnessKind)>> {
        self.py_modules
            .iter()
            .map(|module| {
                Some((
                    joined(root, &format!("{module}.py"))?,
                    SelectionWitnessKind::File,
                ))
            })
            .chain(self.packages.iter().map(|package| {
                Some((
                    joined(root, &package.replace('.', "/"))?,
                    SelectionWitnessKind::Directory,
                ))
            }))
            .collect()
    }
}

/// The directories that hold a captured `pyproject.toml`, the root one spelled empty.
pub(super) fn project_directories<'source>(
    input: &ModulePlacementInput<'source>,
) -> BTreeSet<&'source str> {
    input
        .files()
        .iter()
        .chain(input.context_sources())
        .filter_map(|source| {
            let path = source.path().as_str();
            if path == "pyproject.toml" {
                Some("")
            } else {
                path.strip_suffix("/pyproject.toml")
            }
        })
        .collect()
}

/// The files of `directory` that place the modules of the Python files below it: the manifest
/// of a project, and the file that makes the directory a package. The root is no package.
pub(super) fn context_paths(directory: &str) -> Vec<String> {
    if directory.is_empty() {
        return vec![PROJECT_MANIFEST.to_owned()];
    }
    [PROJECT_MANIFEST, "__init__.py"]
        .map(|name| format!("{directory}/{name}"))
        .to_vec()
}

/// Whether the file at `path` is the manifest of a Python project.
pub(super) fn is_project_manifest(path: &ProjectPath) -> bool {
    path.as_str().rsplit('/').next() == Some(PROJECT_MANIFEST)
}

/// The nearest directory above `path` that is one of `projects`.
fn project_directory<'path>(projects: &BTreeSet<&str>, path: &'path str) -> Option<&'path str> {
    let mut directory = path;
    while let Some((parent, _)) = directory.rsplit_once('/') {
        if projects.contains(parent) {
            return Some(parent);
        }
        directory = parent;
    }
    projects.contains("").then_some("")
}

pub(super) fn local_module(projects: &BTreeSet<&str>, path: &str) -> Option<Vec<String>> {
    let project = project_directory(projects, path);
    let parent = project.unwrap_or_default();
    let relative = if parent.is_empty() {
        path
    } else {
        &path[parent.len() + 1..]
    };
    // Build backends discover a project's packages in its `src` directory; a file outside
    // any project imports from the directory it lies in.
    let relative = project
        .and_then(|_| relative.strip_prefix("src/"))
        .unwrap_or(relative);
    let (module, _) = rift_syntax::PythonExtension::split(relative)?;
    let mut parts = module.split('/').collect::<Vec<_>>();
    if parts
        .last()
        .is_some_and(|part| rift_syntax::PythonName::DunderInit.matches(part))
    {
        parts.pop();
    }
    if parts.is_empty()
        || !parts
            .iter()
            .all(|part| rift_protocol::index::python_identifier_is_valid(part))
    {
        return None;
    }
    Some(parts.into_iter().map(str::to_owned).collect())
}

fn config(source: PackageSource<'_>, syntax: SyntaxLimits) -> Option<Config> {
    let path = source.path().as_str();
    let parent = if path == "pyproject.toml" {
        ""
    } else {
        path.strip_suffix("/pyproject.toml")?
    };
    if source.text().len() > syntax.source_bytes_max() {
        return None;
    }
    let metadata: Metadata = toml::from_str(source.text()).ok()?;
    let system = metadata.build_system?;
    if system.backend_path.is_some() {
        return None;
    }
    let tool = metadata.tool.unwrap_or_default();
    let (build, selection) = match system.build_backend.as_str() {
        "pdm.backend" if system.requires == ["pdm-backend"] => {
            (tool.pdm.unwrap_or_default().build.unwrap_or_default(), None)
        }
        "setuptools.build_meta" if system.requires == ["setuptools==80.9.0"] => {
            if metadata
                .project
                .is_some_and(|project| project.dynamic.is_some_and(|fields| !fields.is_empty()))
            {
                return None;
            }
            let settings = Setuptools::parse(tool.setuptools?)?;
            let selection = Selection {
                py_modules: settings.py_modules.unwrap_or_default(),
                packages: settings.packages.unwrap_or_default(),
            };
            let package_dir = match settings.package_dir {
                None => None,
                Some(mut paths) if paths.len() == 1 => Some(paths.remove("")?),
                Some(_) => return None,
            };
            selection.import_root(None)?;
            if selection
                .py_modules
                .iter()
                .any(|module| module.contains('.'))
            {
                return None;
            }
            (
                Build {
                    package_dir,
                    ..Build::default()
                },
                Some(selection),
            )
        }
        _ => return None,
    };
    Some(Config {
        parent: ProjectPath::new(parent).ok()?,
        build,
        selection,
    })
}

fn joined(parent: &ProjectPath, relative: &str) -> Option<ProjectPath> {
    let relative = if relative == "." { "" } else { relative };
    let relative = ProjectPath::new(relative).ok()?;
    let path = match (parent.as_str(), relative.as_str()) {
        ("", relative) => relative.to_owned(),
        (parent, "") => parent.to_owned(),
        (parent, relative) => format!("{parent}/{relative}"),
    };
    ProjectPath::new(path).ok()
}

fn package_paths<'source>(
    root: &'source ProjectPath,
    files: &'source [PackageSource<'_>],
) -> impl Iterator<Item = (&'source str, &'source str)> {
    files.iter().filter_map(move |file| {
        let path = file.path().as_str();
        let relative = if root.as_str().is_empty() {
            path
        } else {
            path.strip_prefix(root.as_str())?.strip_prefix('/')?
        };
        let (module, rest) = relative.split_once('/')?;
        (rest == "__init__.py").then_some((module, path))
    })
}

fn observation_paths(paths: BTreeSet<ProjectPath>) -> Vec<ObservationPath> {
    paths
        .into_iter()
        .map(|path| ObservationPath(path.as_str().to_owned()))
        .collect()
}

/// The paths a manifest requests with the packages below its import root candidates.
#[derive(Debug)]
pub(super) struct PackagePaths {
    named: BTreeSet<ProjectPath>,
    candidates: [ProjectPath; 2],
}

impl PackagePaths {
    pub(super) fn paths(&self, files: &[PackageSource<'_>]) -> Option<Vec<ObservationPath>> {
        let mut paths = self.named.clone();
        for candidate in &self.candidates {
            for (module, file) in package_paths(candidate, files) {
                paths.insert(joined(candidate, module)?);
                paths.insert(ProjectPath::new(file).ok()?);
            }
        }
        Some(observation_paths(paths))
    }
}

/// Requests path observations without using selected-file absence as filesystem evidence.
pub(super) fn requested_paths(
    metadata: PackageSource<'_>,
    syntax: SyntaxLimits,
) -> Option<RequestedPaths> {
    let config = config(metadata, syntax)?;
    let root = joined(
        &config.parent,
        config.build.package_dir.as_deref().unwrap_or(""),
    )?;
    if let Some(selection) = &config.selection {
        let mut paths = BTreeSet::from([
            config.parent.clone(),
            metadata.path().clone(),
            root.clone(),
            joined(&config.parent, "setup.py")?,
            joined(&config.parent, "setup.cfg")?,
        ]);
        for (path, _) in selection.witnesses(&root)? {
            paths.insert(path);
        }
        return Some(RequestedPaths::Named(observation_paths(paths)));
    }
    let src = joined(&config.parent, "src")?;
    let hook = joined(
        &config.parent,
        config
            .build
            .custom_hook
            .as_deref()
            .unwrap_or("pdm_build.py"),
    )?;
    Some(RequestedPaths::WithPackages(PackagePaths {
        named: BTreeSet::from([
            config.parent,
            metadata.path().clone(),
            root.clone(),
            src.clone(),
            hook,
        ]),
        candidates: [root, src],
    }))
}

fn observation<'paths>(
    paths: &'paths BTreeMap<ObservationPath, Option<ArchiveMemberKind>>,
    path: &ProjectPath,
) -> Option<&'paths Option<ArchiveMemberKind>> {
    paths.get(&ObservationPath(path.as_str().to_owned()))
}

fn directory(
    paths: &BTreeMap<ObservationPath, Option<ArchiveMemberKind>>,
    path: &ProjectPath,
) -> bool {
    matches!(
        observation(paths, path),
        Some(Some(ArchiveMemberKind::Directory))
    )
}

fn regular(
    paths: &BTreeMap<ObservationPath, Option<ArchiveMemberKind>>,
    path: &ProjectPath,
) -> bool {
    matches!(
        observation(paths, path),
        Some(Some(ArchiveMemberKind::File))
    )
}

fn root(
    config: &Config,
    paths: &BTreeMap<ObservationPath, Option<ArchiveMemberKind>>,
) -> Option<ProjectPath> {
    if !directory(paths, &config.parent)
        || config.build.custom_hook.is_some()
        || config.build.run_setuptools == Some(true)
        || config
            .build
            .includes
            .as_ref()
            .is_some_and(|paths| !paths.is_empty())
        || config
            .build
            .excludes
            .as_ref()
            .is_some_and(|paths| !paths.is_empty())
        || !matches!(
            observation(paths, &joined(&config.parent, "pdm_build.py")?),
            Some(None)
        )
    {
        return None;
    }
    if let Some(explicit) = config.build.package_dir.as_deref() {
        let explicit = joined(&config.parent, explicit)?;
        return directory(paths, &explicit).then_some(explicit);
    }
    let src = joined(&config.parent, "src")?;
    match observation(paths, &src)? {
        None | Some(ArchiveMemberKind::File) => Some(config.parent.clone()),
        Some(ArchiveMemberKind::Directory) => Some(src),
        Some(ArchiveMemberKind::Link) => None,
    }
}

fn source_includes(config: &Config) -> Option<Vec<ProjectPath>> {
    let Some(paths) = config.build.source_includes.as_ref() else {
        return Some(vec![joined(&config.parent, "tests")?]);
    };
    paths
        .iter()
        .map(|path| {
            if path
                .chars()
                .any(|character| matches!(character, '*' | '?' | '[' | ']'))
            {
                return None;
            }
            joined(&config.parent, path.trim_end_matches('/'))
        })
        .collect()
}

fn overlaps(first: &ProjectPath, second: &ProjectPath) -> bool {
    first.as_str().is_empty()
        || second.as_str().is_empty()
        || first == second
        || [(first, second), (second, first)]
            .iter()
            .any(|(parent, child)| {
                child
                    .as_str()
                    .strip_prefix(parent.as_str())
                    .is_some_and(|tail| tail.starts_with('/'))
            })
}

fn captured_root(
    metadata: PackageSource<'_>,
    files: &[PackageSource<'_>],
    syntax: SyntaxLimits,
    paths: &BTreeMap<ObservationPath, Option<ArchiveMemberKind>>,
) -> Option<PackageImportRoot> {
    let config = config(metadata, syntax)?;
    if !regular(paths, metadata.path()) {
        return None;
    }
    if let Some(selection) = &config.selection {
        return captured_modules(&config, selection, files, paths);
    }
    let root = root(&config, paths)?;
    let excluded = source_includes(&config)?;
    let mut modules = BTreeSet::new();
    for (module, file) in package_paths(&root, files) {
        if matches!(module, "__pycache__" | "__pypackages__" | "build") {
            continue;
        }
        let package = joined(&root, module)?;
        let file = ProjectPath::new(file).ok()?;
        if !directory(paths, &package)
            || !regular(paths, &file)
            || excluded.iter().any(|path| overlaps(path, &package))
        {
            continue;
        }
        modules.insert(module.to_owned());
    }
    PackageImportRoot::new(
        (!root.as_str().is_empty()).then_some(root),
        modules.into_iter().collect(),
        PackageImportRootOrigin::Pdm,
    )
    .ok()
}

fn captured_modules(
    config: &Config,
    selection: &Selection,
    files: &[PackageSource<'_>],
    paths: &BTreeMap<ObservationPath, Option<ArchiveMemberKind>>,
) -> Option<PackageImportRoot> {
    let root = joined(
        &config.parent,
        config.build.package_dir.as_deref().unwrap_or(""),
    )?;
    if !directory(paths, &config.parent)
        || !directory(paths, &root)
        || !matches!(
            observation(paths, &joined(&config.parent, "setup.py")?),
            Some(None)
        )
        || !matches!(
            observation(paths, &joined(&config.parent, "setup.cfg")?),
            Some(None)
        )
    {
        return None;
    }
    for (path, kind) in selection.witnesses(&root)? {
        let proven = match kind {
            SelectionWitnessKind::File => {
                regular(paths, &path) && files.iter().any(|file| file.path() == &path)
            }
            SelectionWitnessKind::Directory => directory(paths, &path),
        };
        if !proven {
            return None;
        }
    }
    selection.import_root((!root.as_str().is_empty()).then_some(root))
}

/// A setuptools source distribution records archive-relative paths, even when
/// the import prefix is src/. Both metadata files must have the same parent.
fn egg_info_root(
    project: &str,
    files: &[PackageSource<'_>],
    context: &[PackageSource<'_>],
    maximum: usize,
) -> Option<PackageImportRoot> {
    use rift_dependency::normalized_python_distribution_name as normalized;
    let mut directory = None;
    let mut top = None;
    let mut sources = None;
    for file in files.iter().chain(context) {
        let path = file.path().as_str();
        for (index, _) in path.match_indices(".egg-info/") {
            let parent = &path[..index];
            if directory
                .replace(parent)
                .is_some_and(|earlier| earlier != parent)
            {
                return None;
            }
            let slot = match &path[index + ".egg-info/".len()..] {
                "top_level.txt" => &mut top,
                "SOURCES.txt" => &mut sources,
                _ => continue,
            };
            if file.text().len() > maximum || slot.replace(file.text()).is_some() {
                return None;
            }
        }
    }
    let (parent, name) = directory?.rsplit_once('/').unwrap_or(("", directory?));
    if normalized(name) != normalized(project) {
        return None;
    }
    let prefix = if parent.is_empty() {
        None
    } else {
        Some(ProjectPath::new(parent).ok()?)
    };
    let mut listed = BTreeSet::new();
    for path in sources?.lines() {
        if path.is_empty() || ProjectPath::new(path).ok()?.as_str() != path {
            return None;
        }
        listed.insert(path);
    }
    let mut witnessed = BTreeSet::new();
    let mut admitted = BTreeSet::new();
    for file in files {
        let path = file.path().as_str();
        if !listed.contains(path) {
            continue;
        }
        let relative = match prefix.as_ref() {
            None => path,
            Some(prefix) => {
                let Some(tail) = path
                    .strip_prefix(prefix.as_str())
                    .and_then(|tail| tail.strip_prefix('/'))
                else {
                    continue;
                };
                tail
            }
        };
        let Some((module, _)) = rift_syntax::PythonExtension::split(relative) else {
            continue;
        };
        if module
            .split('/')
            .all(rift_protocol::index::python_identifier_is_valid)
        {
            witnessed.insert(module.split('/').next()?);
        }
        admitted.insert(path.to_owned());
    }
    let modules = top?.lines().map(str::to_owned).collect::<Vec<_>>();
    if modules
        .iter()
        .any(|name| !witnessed.contains(name.as_str()))
    {
        return None;
    }
    PackageImportRoot::egg_info(prefix, modules, admitted).ok()
}

/// Establishes import roots from captured build metadata and paths without running a build backend.
/// Incomplete layout stays unresolved.
pub(super) fn import_roots(input: &ModulePlacementInput<'_>) -> Vec<PackageImportRoot> {
    if let rift_protocol::identity::SymbolNamespace::Package { manager, name, .. } =
        input.namespace()
        && manager == "pypi"
        && input
            .files()
            .iter()
            .chain(input.context_sources())
            .any(|source| source.path().as_str().contains(".egg-info/"))
    {
        return egg_info_root(
            name,
            input.files(),
            input.context_sources(),
            input.syntax().source_bytes_max(),
        )
        .into_iter()
        .collect();
    }
    let Some(paths) = input.build_paths() else {
        return Vec::new();
    };
    input
        .files()
        .iter()
        .chain(input.context_sources())
        .filter_map(|metadata| captured_root(*metadata, input.files(), input.syntax(), paths))
        .collect()
}

#[cfg(test)]
mod tests;
