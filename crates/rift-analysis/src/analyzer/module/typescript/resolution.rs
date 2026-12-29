//! TypeScript file lookup modes from captured compiler and package settings.

use super::compiler_options::{CompilerOptions, PackageLookup, PackageOptions};
use super::internal_modules::NestedManifest;
use super::{
    EXPANDED_TARGET_BYTES_MAX, Exports, Loader, ModuleType, PACKAGE_MANIFEST, consumer_conditions,
    expanded_pattern, export_subpath_is_valid, folder_path, manifest_directory,
};
use crate::PackageSource;
use rift_syntax::{EcmaScriptExtension, ShippedLanguage};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

mod ownership;
mod programs;
use ownership::RootSelection;
#[cfg(test)]
pub(crate) use programs::PROGRAM_WORK;

/// The folder npm installs dependencies into.
const NODE_MODULES: &str = "node_modules";
const TSCONFIG: &str = "tsconfig.json";
const TSCONFIG_STEM: &str = "tsconfig";
const JSCONFIG: &str = "jsconfig.json";
const WORKSPACE_MANIFEST: &str = "pnpm-workspace.yaml";
/// The lock file only npm writes.
pub(crate) const NPM_LOCK: &str = "package-lock.json";

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ResolutionModes {
    configs: Arc<BTreeMap<String, Arc<PackageOptions>>>,
    packages: Arc<BTreeMap<String, Loader>>,
    parsed: Arc<BTreeMap<String, Arc<ParsedConfig>>>,
    effective: Arc<BTreeMap<String, Option<Arc<CompilerOptions>>>>,
    selections: Arc<BTreeMap<String, Arc<RootSelection>>>,
    roots: Arc<BTreeMap<String, String>>,
    projects: Arc<BTreeMap<String, Vec<String>>>,
    agreed_roots: Arc<BTreeSet<String>>,
    selectors: Arc<BTreeMap<String, BTreeSet<String>>>,
    membership: Arc<BTreeMap<String, BTreeMap<String, usize>>>,
    #[serde(skip)]
    programs: programs::Programs,
    #[serde(skip)]
    source_count: usize,
    #[serde(skip)]
    source_identities: crate::static_resolution::SortedMap<String, rift_core::FileKey>,
    #[serde(skip)]
    predecessor: Predecessor,
    dependents: Arc<BTreeMap<String, BTreeSet<String>>>,
    #[serde(skip)]
    identities: Arc<BTreeMap<String, Option<rift_core::FileKey>>>,
    #[serde(skip)]
    changed: Arc<BTreeSet<String>>,
}

#[derive(Debug, Clone, Default)]
struct Predecessor(std::sync::Weak<ResolutionModes>);

impl PartialEq for Predecessor {
    fn eq(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}
impl Eq for Predecessor {}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    #[serde(default, deserialize_with = "readable_default")]
    compiler_options: CompilerOptions,
    #[serde(default, deserialize_with = "super::compiler_options::readable")]
    extends: Option<Extends>,
    #[serde(default, deserialize_with = "super::compiler_options::readable")]
    files: Option<Vec<String>>,
    #[serde(default, deserialize_with = "super::compiler_options::readable")]
    include: Option<Vec<String>>,
    #[serde(default, deserialize_with = "super::compiler_options::readable")]
    exclude: Option<Vec<String>>,
    #[serde(default, deserialize_with = "readable_default")]
    references: Vec<Reference>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
struct Reference {
    path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(untagged)]
enum Extends {
    Path(String),
    Paths(Vec<String>),
}

/// A configuration is parsed once for its captured identity, even when several roots extend it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct ParsedConfig {
    config: Option<Config>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static CONFIG_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn readable_default<'de, T: serde::de::DeserializeOwned + Default, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<T, D::Error> {
    Ok(super::compiler_options::readable(deserializer)?.unwrap_or_default())
}

impl Config {
    fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (options, tracker) = self.compiler_options.retained_size(tracker);
        let (files, tracker) = self.files.get_heap_size_with_tracker(tracker);
        let (include, tracker) = self.include.get_heap_size_with_tracker(tracker);
        let (exclude, mut tracker) = self.exclude.get_heap_size_with_tracker(tracker);
        let mut bytes = options
            .saturating_add(files)
            .saturating_add(include)
            .saturating_add(exclude);
        let inherited: &[String] = match &self.extends {
            Some(Extends::Path(path)) => std::slice::from_ref(path),
            Some(Extends::Paths(paths)) => paths,
            None => &[],
        };
        bytes = bytes.saturating_add(
            inherited
                .len()
                .saturating_mul(std::mem::size_of::<String>()),
        );
        for path in inherited
            .iter()
            .chain(self.references.iter().map(|reference| &reference.path))
        {
            let (size, next) = path.get_heap_size_with_tracker(tracker);
            bytes = bytes.saturating_add(size);
            tracker = next;
        }
        (bytes, tracker)
    }

    fn parse(text: &str) -> Option<Self> {
        #[cfg(test)]
        CONFIG_PARSES.set(CONFIG_PARSES.get() + 1);
        let mut reader = serde_json_lenient::Deserializer::from_str(text);
        let parsed = match serde_json::Value::deserialize(&mut reader)
            .and_then(|value| reader.end().map(|()| value))
        {
            Ok(value) => value,
            Err(error) => {
                rift_tracing::warn!(component = "analysis", %error, "configuration could not be read");
                return None;
            }
        };
        match serde_json::from_value(parsed) {
            Ok(config) => Some(config),
            Err(error) => {
                rift_tracing::warn!(component = "analysis", %error, "configuration could not be read");
                None
            }
        }
    }

    #[cfg(test)]
    fn read(
        path: &str,
        sources: &BTreeMap<&str, &str>,
        visiting: &mut BTreeSet<String>,
        memo: &mut BTreeMap<String, Option<Arc<CompilerOptions>>>,
    ) -> Option<CompilerOptions> {
        ResolutionModes::default().read_options(path, sources, visiting, memo)
    }
}

impl ResolutionModes {
    fn read_options(
        &mut self,
        path: &str,
        sources: &BTreeMap<&str, &str>,
        visiting: &mut BTreeSet<String>,
        memo: &mut BTreeMap<String, Option<Arc<CompilerOptions>>>,
    ) -> Option<CompilerOptions> {
        if let Some(options) = memo.get(path) {
            return options.as_deref().cloned();
        }
        if visiting.len() >= 64 || !visiting.insert(path.to_owned()) {
            return None;
        }
        let parsed = Arc::make_mut(&mut self.parsed)
            .entry(path.to_owned())
            .or_insert_with(|| {
                Arc::new(ParsedConfig {
                    config: sources.get(path).and_then(|text| Config::parse(text)),
                })
            });
        let parsed = Arc::clone(parsed);
        let result = parsed.config.as_ref().map(|config| {
            let mut options = CompilerOptions::default();
            let mut selection = RootSelection::default();
            let inherited: &[String] = match &config.extends {
                Some(Extends::Path(path)) => std::slice::from_ref(path),
                Some(Extends::Paths(paths)) => paths,
                None => &[],
            };
            let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
            let mut probes = BTreeSet::new();
            for base in inherited {
                let base = config_path(directory, base, sources, &mut probes);
                let inherited = base.and_then(|base| {
                    probes.insert(base.clone());
                    let options = self.read_options(&base, sources, visiting, memo);
                    if let Some(inherited) = self.selections.get(&base) {
                        selection.merge(inherited.as_ref().clone());
                    }
                    options
                });
                if let Some(inherited) = inherited {
                    options.merge(inherited);
                } else {
                    rift_tracing::warn!(
                        component = "analysis",
                        "configuration base is not captured"
                    );
                    options.has_unread_base = true;
                    options.can_ask_for_node = true;
                }
            }
            for probe in probes {
                Arc::make_mut(&mut self.dependents)
                    .entry(probe)
                    .or_default()
                    .insert(path.to_owned());
            }
            selection.merge(RootSelection::written_in(config, directory));
            Arc::make_mut(&mut self.selections).insert(path.to_owned(), Arc::new(selection));
            options.merge(config.compiler_options.clone().written_in(directory));
            if path.rsplit('/').next() == Some(JSCONFIG) {
                options.javascript_default();
            }
            options
        });
        visiting.remove(path);
        memo.insert(path.to_owned(), result.clone().map(Arc::new));
        result
    }
}

#[derive(Deserialize)]
struct ConfigPackage {
    tsconfig: Option<serde_json::Value>,
    exports: Option<Exports>,
}

fn config_file(
    sources: &BTreeMap<&str, &str>,
    path: String,
    probes: &mut BTreeSet<String>,
) -> Option<String> {
    probes.insert(path.clone());
    if sources.contains_key(path.as_str()) {
        Some(path)
    } else if !path.ends_with(EcmaScriptExtension::Json.as_str()) {
        let path = format!("{path}{}", EcmaScriptExtension::Json.as_str());
        probes.insert(path.clone());
        sources.contains_key(path.as_str()).then_some(path)
    } else {
        None
    }
}

/// The target of an export, with the part its key captured in place of every star.
fn expanded_target(target: &str, capture: Option<&str>) -> Option<String> {
    capture.map_or_else(
        || Some(target.to_owned()),
        |capture| expanded_pattern(target, capture, EXPANDED_TARGET_BYTES_MAX),
    )
}

fn configuration_export(exports: &Exports, rest: &str) -> Option<String> {
    let subpath = if rest.is_empty() {
        ".".to_owned()
    } else {
        format!("./{rest}")
    };
    let (target, capture) = match exports {
        Exports::Direct(path) if rest.is_empty() => Some((path.as_str(), None)),
        Exports::Subpaths(_) => exports
            .subpath_claim(&subpath)
            .and_then(|(target, capture)| {
                target
                    .selected_target(
                        false,
                        consumer_conditions(ShippedLanguage::TypeScript, Loader::CommonJs),
                    )
                    .map(|path| (path, capture))
            }),
        Exports::Direct(_) => None,
    }?;
    expanded_target(target, capture)
}

fn config_path(
    directory: &str,
    base: &str,
    sources: &BTreeMap<&str, &str>,
    probes: &mut BTreeSet<String>,
) -> Option<String> {
    if base.starts_with("./") || base.starts_with("../") {
        return config_file(sources, folder_path(directory, base)?, probes);
    }
    // getExtendsConfigPath uses nodeNextJsonConfigResolver: JSON with require/node conditions.
    let split = if base.starts_with('@') {
        base.find('/')
            .and_then(|first| base[first + 1..].find('/').map(|next| first + 1 + next))
    } else {
        base.find('/')
    };
    let (name, rest) = split.map_or((base, ""), |split| (&base[..split], &base[split + 1..]));
    if name.is_empty() {
        return None;
    }
    let mut directory = Some(directory);
    while let Some(folder) = directory {
        let package = folder_path(folder, &format!("{NODE_MODULES}/{name}"))?;
        probes.insert(format!("{package}/{PACKAGE_MANIFEST}"));
        let manifest = sources
            .get(format!("{package}/{PACKAGE_MANIFEST}").as_str())
            .and_then(|text| serde_json::from_str::<ConfigPackage>(text).ok());
        if let Some(exports) = manifest
            .as_ref()
            .and_then(|manifest| manifest.exports.as_ref())
        {
            let exported = configuration_export(exports, rest);
            if let Some(target) = exported
                && target
                    .strip_prefix("./")
                    .is_some_and(export_subpath_is_valid)
                && target.ends_with(EcmaScriptExtension::Json.as_str())
            {
                let path = folder_path(&package, &target)?;
                probes.insert(path.clone());
                if path.starts_with(&format!("{package}/")) && sources.contains_key(path.as_str()) {
                    return Some(path);
                }
            }
        } else {
            let candidate = if rest.is_empty() {
                package.clone()
            } else {
                format!("{package}/{rest}")
            };
            if let Some(path) = config_file(sources, candidate.clone(), probes) {
                return Some(path);
            }
            probes.insert(format!("{candidate}/{PACKAGE_MANIFEST}"));
            let nested = (!rest.is_empty())
                .then(|| {
                    sources
                        .get(format!("{candidate}/{PACKAGE_MANIFEST}").as_str())
                        .and_then(|text| serde_json::from_str::<ConfigPackage>(text).ok())
                })
                .flatten();
            let config = nested
                .as_ref()
                .or_else(|| rest.is_empty().then_some(manifest.as_ref()).flatten())
                .and_then(|manifest| manifest.tsconfig.as_ref())
                .and_then(serde_json::Value::as_str)
                .filter(|path| !path.is_empty());
            if let Some(config) = config
                && let Some(path) = config_file(sources, folder_path(&candidate, config)?, probes)
            {
                return Some(path);
            }
            if let Some(path) = config_file(sources, format!("{candidate}/{TSCONFIG_STEM}"), probes)
            {
                return Some(path);
            }
        }
        directory = folder
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .or_else(|| (!folder.is_empty()).then_some(""));
    }
    None
}

/// The sources that can state a package manifest or a compiler configuration, in their order.
pub(crate) fn configuration_sources<'a>(
    sources: impl Iterator<Item = PackageSource<'a>>,
) -> Vec<PackageSource<'a>> {
    let mut extensions = BTreeMap::new();
    sources
        .filter(|source| {
            let path = source.path().as_str();
            let name = path.rsplit('/').next().unwrap_or(path);
            let extension = name.rsplit_once('.').map(|(_, extension)| extension);
            *extensions
                .entry(extension)
                .or_insert_with(|| extension.is_none_or(can_configure))
        })
        .collect()
}

/// Whether the file at `path` states neither a package manifest nor a compiler configuration
/// by its extension.
pub(crate) fn states_no_configuration(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let extension = name.rsplit_once('.').map(|(_, extension)| extension);
    extension.is_some_and(|extension| !can_configure(extension))
}

/// Whether a file with this extension can state a package manifest or a compiler
/// configuration. A source file states neither, so no `extends` reaches one.
fn can_configure(extension: &str) -> bool {
    let language = rift_syntax::registry::provider_for_extension(extension)
        .and_then(|provider| ShippedLanguage::of(provider.language()));
    !language.is_some_and(|language| {
        language.is_ecmascript()
            || matches!(
                language,
                ShippedLanguage::Rust
                    | ShippedLanguage::Python
                    | ShippedLanguage::Java
                    | ShippedLanguage::Kotlin
                    | ShippedLanguage::KotlinScript
            )
    })
}

impl ResolutionModes {
    pub(crate) fn publication(
        input: &crate::ModulePlacementInput<'_>,
        previous: Option<&Arc<Self>>,
    ) -> Arc<Self> {
        let sources = || input.files().iter().chain(input.context_sources()).copied();
        let inputs = configuration_sources(sources());
        let same = previous.is_some_and(|held| {
            inputs.len() == held.identities.len()
                && inputs.iter().all(|source| {
                    source.identity().is_some()
                        && held
                            .identities
                            .get(source.path().as_str())
                            .and_then(Option::as_ref)
                            == source.identity()
                })
        });
        if let Some(previous) = previous.filter(|_| same) {
            return Arc::clone(previous);
        }
        let mut next = Self::updated(inputs.into_iter(), previous.map(Arc::as_ref));
        next.predecessor = Predecessor(previous.map(Arc::downgrade).unwrap_or_default());
        Arc::new(next)
    }

    #[cfg(test)]
    pub(crate) fn captured<'a>(sources: impl Iterator<Item = PackageSource<'a>>) -> Self {
        Self::updated(sources, None)
    }

    /// Retains parsed files and inherited options whose captured inputs did not change.
    pub(crate) fn updated<'a>(
        sources: impl Iterator<Item = PackageSource<'a>>,
        previous: Option<&Self>,
    ) -> Self {
        let sources = configuration_sources(sources);
        let configs = sources
            .iter()
            .map(|source| (source.path().as_str(), source.text()))
            .collect::<BTreeMap<_, _>>();
        let identities = sources
            .iter()
            .map(|source| {
                (
                    source.path().as_str().to_owned(),
                    source.identity().cloned(),
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut modes = previous.cloned().unwrap_or_default();
        let dirty = modes.invalidate_inputs(identities);
        Arc::make_mut(&mut modes.roots).clear();
        Arc::make_mut(&mut modes.packages).clear();
        let mut memo = std::mem::take(Arc::make_mut(&mut modes.effective));
        modes.root_sources(&sources);
        let roots = modes.roots.values().cloned().collect::<Vec<_>>();
        let root_paths = modes.roots.values().cloned().collect::<BTreeSet<_>>();
        Arc::make_mut(&mut modes.projects).retain(|root, _| root_paths.contains(root));
        Arc::make_mut(&mut modes.membership).retain(|root, _| root_paths.contains(root));
        let reachable = modes
            .projects
            .values()
            .flatten()
            .cloned()
            .chain(roots.iter().cloned())
            .collect::<BTreeSet<_>>();
        for path in dirty.iter().filter(|path| reachable.contains(*path)) {
            let options = modes.read_options(path, &configs, &mut BTreeSet::new(), &mut memo);
            if let Some(options) = options {
                Arc::make_mut(&mut modes.configs)
                    .insert(path.clone(), Arc::new(options.packages()));
            } else {
                Arc::make_mut(&mut modes.configs).remove(path);
            }
        }
        for root in roots {
            if modes.projects.get(&root).is_some_and(|projects| {
                projects.iter().all(|path| {
                    !dirty.contains(path)
                        || previous.is_some_and(|previous| {
                            previous
                                .parsed
                                .get(path)
                                .and_then(|parsed| parsed.config.as_ref())
                                .map(|config| &config.references)
                                == modes
                                    .parsed
                                    .get(path)
                                    .and_then(|parsed| parsed.config.as_ref())
                                    .map(|config| &config.references)
                        })
                })
            }) {
                continue;
            }
            modes.read_project(root, &configs, &mut memo);
        }
        modes.update_selectors(&dirty, previous);
        modes.effective = Arc::new(memo);
        modes.update_agreement(previous);
        modes
    }

    fn update_agreement(&mut self, previous: Option<&Self>) {
        self.agreed_roots = Arc::new(
            self.projects
                .iter()
                .filter_map(|(root, projects)| {
                    let options = self.configs.get(root)?;
                    projects
                        .iter()
                        .all(|path| {
                            self.configs
                                .get(path)
                                .is_some_and(|other| options.same_paths(other))
                        })
                        .then(|| root.clone())
                })
                .collect(),
        );
        if let Some(previous) = previous {
            Arc::make_mut(&mut self.changed).extend(
                previous
                    .agreed_roots
                    .symmetric_difference(&self.agreed_roots)
                    .cloned(),
            );
            Arc::make_mut(&mut self.changed).retain(|path| {
                previous.configs.get(path) != self.configs.get(path)
                    || previous.selections.get(path) != self.selections.get(path)
                    || previous.projects.get(path) != self.projects.get(path)
                    || self.projects.get(path).into_iter().flatten().any(|config| {
                        previous.selections.get(config) != self.selections.get(config)
                    })
                    || previous.agreed_roots.contains(path) != self.agreed_roots.contains(path)
                    || previous.roots != self.roots
            });
        }
        for root in self
            .projects
            .keys()
            .filter(|root| self.configs.contains_key(*root) && !self.agreed_roots.contains(*root))
        {
            if previous.is_none_or(|previous| {
                !previous.configs.contains_key(root) || previous.agreed_roots.contains(root)
            }) {
                rift_tracing::warn!(
                    component = "analysis",
                    configuration = root.as_str(),
                    "referenced configurations disagree on path mappings"
                );
            }
        }
    }

    fn update_selectors(&mut self, dirty: &BTreeSet<String>, previous: Option<&Self>) {
        if let Some(previous) = previous {
            for (root, projects) in self.projects.iter() {
                if previous.projects.get(root) != Some(projects)
                    || projects
                        .iter()
                        .any(|path| previous.selections.get(path) != self.selections.get(path))
                {
                    Arc::make_mut(&mut self.changed).insert(root.clone());
                }
            }
        }
        for path in dirty {
            if let Some(selection) = previous.and_then(|previous| previous.selections.get(path)) {
                let directory = path.rsplit_once('/').map_or("", |(folder, _)| folder);
                for prefix in selection.prefixes(directory) {
                    if let Some(configs) = Arc::make_mut(&mut self.selectors).get_mut(&prefix) {
                        configs.remove(path);
                    }
                }
            }
        }
        for (path, selection) in self.selections.iter() {
            if previous.is_some() && !dirty.contains(path) {
                continue;
            }
            let directory = path.rsplit_once('/').map_or("", |(folder, _)| folder);
            for prefix in selection.prefixes(directory) {
                Arc::make_mut(&mut self.selectors)
                    .entry(prefix)
                    .or_default()
                    .insert(path.clone());
            }
        }
        Arc::make_mut(&mut self.selectors).retain(|_, configs| !configs.is_empty());
        let reachable = self.projects.values().flatten().collect::<BTreeSet<_>>();
        Arc::make_mut(&mut self.configs).retain(|path, _| reachable.contains(path));
    }

    fn read_project(
        &mut self,
        root: String,
        configs: &BTreeMap<&str, &str>,
        memo: &mut BTreeMap<String, Option<Arc<CompilerOptions>>>,
    ) {
        let mut pending = vec![root.clone()];
        let mut seen = BTreeSet::new();
        let mut projects = Vec::new();
        while let Some(path) = pending.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            if let Some(options) = self.read_options(&path, configs, &mut BTreeSet::new(), memo) {
                Arc::make_mut(&mut self.configs).insert(path.clone(), Arc::new(options.packages()));
            }
            let references = self
                .parsed
                .get(&path)
                .and_then(|parsed| parsed.config.as_ref())
                .map(|config| config.references.clone())
                .unwrap_or_default();
            let directory = path.rsplit_once('/').map_or("", |(folder, _)| folder);
            for reference in references.into_iter().rev() {
                let Some(candidate) = folder_path(directory, &reference.path) else {
                    continue;
                };
                let target = if configs.contains_key(candidate.as_str())
                    || candidate.ends_with(EcmaScriptExtension::Json.as_str())
                {
                    candidate
                } else if candidate.is_empty() {
                    TSCONFIG.to_owned()
                } else {
                    format!("{}/{TSCONFIG}", candidate.trim_end_matches('/'))
                };
                pending.push(target);
            }
            projects.push(path);
        }
        Arc::make_mut(&mut self.membership).insert(
            root.clone(),
            projects
                .iter()
                .enumerate()
                .map(|(rank, path)| (path.clone(), if rank == 0 { usize::MAX } else { rank }))
                .collect(),
        );
        Arc::make_mut(&mut self.projects).insert(root, projects);
    }

    fn root_sources(&mut self, sources: &[PackageSource<'_>]) {
        for source in sources {
            let path = source.path().as_str();
            if let Some(directory) = manifest_directory(path) {
                let module = serde_json::from_str::<NestedManifest>(source.text())
                    .is_ok_and(|manifest| manifest.module_type == Some(ModuleType::Module));
                Arc::make_mut(&mut self.packages).insert(directory.to_owned(), loader(module));
            } else if let Some(directory) = path.strip_suffix(TSCONFIG).or_else(|| path.strip_suffix(JSCONFIG))
                && (directory.is_empty() || directory.ends_with('/'))
                // A dependency's own tsconfig.json does not scope its files: the program's
                // options apply to every file it loads, as TypeScript's program.ts does.
                && !path
                    .split('/')
                    .any(|segment| segment == NODE_MODULES)
            {
                let directory = directory.trim_end_matches('/').to_owned();
                // TypeScript takes tsconfig before jsconfig in the same folder.
                let root = Arc::make_mut(&mut self.roots)
                    .entry(directory)
                    .or_insert_with(|| path.to_owned());
                if path.ends_with(&format!("/{TSCONFIG}")) || path == TSCONFIG {
                    path.clone_into(root);
                }
            }
        }
    }

    fn invalidate_inputs(
        &mut self,
        identities: BTreeMap<String, Option<rift_core::FileKey>>,
    ) -> BTreeSet<String> {
        let mut dirty = BTreeSet::new();
        for path in self.identities.keys().chain(identities.keys()) {
            let held = self.identities.get(path);
            if held != identities.get(path) || held.is_some_and(Option::is_none) {
                dirty.insert(path.clone());
            }
        }
        let mut pending = dirty.iter().cloned().collect::<Vec<_>>();
        while let Some(path) = pending.pop() {
            if let Some(dependents) = self.dependents.get(&path) {
                for dependent in dependents {
                    if dirty.insert(dependent.clone()) {
                        pending.push(dependent.clone());
                    }
                }
            }
        }
        for path in &dirty {
            if self.identities.get(path) != identities.get(path)
                || identities.get(path).is_none_or(Option::is_none)
            {
                Arc::make_mut(&mut self.parsed).remove(path);
            }
            Arc::make_mut(&mut self.effective).remove(path);
            Arc::make_mut(&mut self.selections).remove(path);
        }
        Arc::make_mut(&mut self.dependents).retain(|_, dependents| {
            dependents.retain(|path| !dirty.contains(path));
            !dependents.is_empty()
        });
        self.changed = Arc::new(dirty.clone());
        self.identities = Arc::new(identities);
        dirty
    }

    /// Identity checks reuse captured keys; source text is never compared or hashed. Of the
    /// lock file of npm only its presence counts, which names the package manager.
    pub(crate) fn same_manifests<'a>(
        &self,
        sources: impl Iterator<Item = PackageSource<'a>>,
    ) -> bool {
        let mut count = 0;
        let mut is_locked = false;
        for source in sources {
            let path = source.path().as_str();
            is_locked |= path == NPM_LOCK;
            if manifest_directory(path).is_none() && !path.ends_with(WORKSPACE_MANIFEST) {
                continue;
            }
            count += 1;
            if source.identity().is_none()
                || self.identities.get(path).and_then(Option::as_ref) != source.identity()
            {
                return false;
            }
        }
        is_locked == self.identities.contains_key(NPM_LOCK)
            && count
                == self
                    .identities
                    .keys()
                    .filter(|path| {
                        manifest_directory(path).is_some() || path.ends_with(WORKSPACE_MANIFEST)
                    })
                    .count()
    }

    pub(crate) fn changes_after(&self, before: &Arc<Self>) -> Option<&BTreeSet<String>> {
        static EMPTY: BTreeSet<String> = BTreeSet::new();
        if std::ptr::eq(self, Arc::as_ptr(before)) {
            return Some(&EMPTY);
        }
        self.predecessor
            .0
            .ptr_eq(&Arc::downgrade(before))
            .then_some(&self.changed)
    }

    /// Node module modes preserve import calls even in a `CommonJS` source file.
    pub(crate) fn dynamic_import_mode(&self, from: &str) -> Loader {
        loader(self.package_lookup(from) == PackageLookup::Node)
    }

    /// The selected program, or the captured nearest options when no program owns the file.
    pub(crate) fn package_options(&self, from: &str) -> Option<&PackageOptions> {
        let path = self
            .owned_configuration(from)
            .or_else(|| nearest(&self.roots, from).map(String::as_str))?;
        self.configs.get(path).map(Arc::as_ref)
    }

    /// What the paths of the configuration give for `specifier` in `from`: `None` when that is
    /// not known, `Some(None)` when they give no file.
    #[allow(clippy::option_option)]
    pub(crate) fn mapped_answer(&self, from: &str, specifier: &str) -> Option<Option<&str>> {
        if !self.owns(from) {
            return None;
        }
        self.programs.mapped_answer(from, specifier)
    }

    pub(crate) fn owns(&self, from: &str) -> bool {
        self.owned_configuration(from).is_some()
            && self
                .package_options(from)
                .is_some_and(|options| options.selectable)
    }

    fn owned_configuration(&self, from: &str) -> Option<&str> {
        if self.roots.is_empty() {
            return None;
        }
        self.programs.owner(from).or_else(|| {
            (!self.programs.contains(from))
                .then(|| self.configuration_owner(from).0)
                .flatten()
        })
    }

    /// Selection wins. Unselected files use the nearest root only when its referenced
    /// configurations agree on baseUrl and paths. Imports never decide ownership.
    fn configuration_owner(&self, from: &str) -> (Option<&str>, bool) {
        if let Some(owner) = self.direct_configuration(from) {
            return (Some(owner), false);
        }
        let Some(root) = nearest(&self.roots, from) else {
            return (None, false);
        };
        if !self.configs.contains_key(root) {
            return (None, false);
        }
        let agrees = self.agreed_roots.contains(root);
        (agrees.then_some(root.as_str()), !agrees)
    }

    pub(crate) fn file_options(&self, from: &str) -> impl serde::Serialize + '_ {
        (
            self.owned_configuration(from),
            self.package_lookup(from),
            self.owns(from),
            self.package_options(from).map(|options| {
                (
                    options.can_ask_for_node,
                    options.javascript,
                    &options.conditions,
                )
            }),
            self.loaders(from),
        )
    }

    fn direct_configuration(&self, from: &str) -> Option<&str> {
        let root = nearest(&self.roots, from)?;
        if root.rsplit('/').next() == Some(JSCONFIG) {
            for end in from
                .rmatch_indices('/')
                .map(|(end, _)| end)
                .chain(std::iter::once(0))
            {
                if let Some(parent) = self.roots.get(&from[..end])
                    && parent.rsplit('/').next() == Some(TSCONFIG)
                    && let Some(owner) = self.selected_configuration(parent, from)
                {
                    return Some(owner);
                }
            }
        }
        self.selected_configuration(root, from)
    }

    fn selected_configuration<'a>(&'a self, root: &'a str, from: &str) -> Option<&'a str> {
        if from.split('/').any(|part| part == NODE_MODULES) {
            return Some(root);
        }
        let membership = self.membership.get(root)?;
        let mut selected = None;
        for end in std::iter::once(from.len())
            .chain(from.rmatch_indices('/').map(|(end, _)| end))
            .chain(std::iter::once(0))
        {
            let Some(configs) = self.selectors.get(&from[..end]) else {
                continue;
            };
            for path in configs {
                let Some(rank) = membership.get(path) else {
                    continue;
                };
                if selected
                    .as_ref()
                    .is_some_and(|(earlier, _)| *earlier <= rank)
                {
                    continue;
                }
                let directory = path.rsplit_once('/').map_or("", |(folder, _)| folder);
                let javascript = rift_syntax::registry::provider_for_extension(
                    from.rsplit('.').next().unwrap_or_default(),
                )
                .and_then(|provider| ShippedLanguage::of(provider.language()))
                    == Some(ShippedLanguage::JavaScript);
                if javascript
                    && !self
                        .configs
                        .get(path)
                        .is_some_and(|options| options.javascript)
                {
                    continue;
                }
                if self.selections.get(path)?.accepts(from, directory) {
                    selected = Some((rank, path.as_str()));
                }
            }
        }
        selected.map(|(_, path)| path)
    }

    pub(crate) fn package_lookup(&self, from: &str) -> PackageLookup {
        self.package_options(from)
            .map_or(PackageLookup::Unstated, |options| options.lookup)
    }

    /// The loader of an import call and that of a static import in the files of `directory`.
    /// The extension of a file can decide the second in place of the manifest, but only where
    /// the options select Node module modes.
    pub(crate) fn loaders(&self, from: &str) -> (Loader, Loader) {
        match self.dynamic_import_mode(from) {
            Loader::Module => (Loader::Module, self.mode(from)),
            Loader::CommonJs => (Loader::CommonJs, Loader::CommonJs),
        }
    }

    /// The module format the nearest manifest states.
    fn package_loader(&self, from: &str) -> Loader {
        nearest(&self.packages, from)
            .copied()
            .unwrap_or(Loader::CommonJs)
    }

    pub(crate) fn mode(&self, from: &str) -> Loader {
        if self.dynamic_import_mode(from) != Loader::Module {
            return Loader::CommonJs;
        }
        if [
            EcmaScriptExtension::Dmts,
            EcmaScriptExtension::Mts,
            EcmaScriptExtension::Mjs,
        ]
        .iter()
        .any(|extension| from.ends_with(extension.as_str()))
        {
            return Loader::Module;
        }
        if [
            EcmaScriptExtension::Dcts,
            EcmaScriptExtension::Cts,
            EcmaScriptExtension::Cjs,
        ]
        .iter()
        .any(|extension| from.ends_with(extension.as_str()))
        {
            return Loader::CommonJs;
        }
        self.package_loader(from)
    }

    pub(crate) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;

        let (configs, tracker) =
            rift_protocol::retained_map_material(&self.configs, tracker, |options, tracker| {
                rift_protocol::retained_arc_material(
                    options,
                    tracker,
                    PackageOptions::retained_size,
                )
            });
        let (packages, tracker) =
            rift_protocol::retained_map_material(&self.packages, tracker, |_, tracker| {
                (0, tracker)
            });
        let (identities, tracker) = self.identities.get_heap_size_with_tracker(tracker);
        let (source_ids, tracker) =
            self.source_identities
                .retained_size(tracker, |path, key, tracker| {
                    let (path, tracker) = path.get_heap_size_with_tracker(tracker);
                    let (key, tracker) = key.get_heap_size_with_tracker(tracker);
                    (path.saturating_add(key), tracker)
                });
        let identities = identities.saturating_add(source_ids);
        let (dependencies, tracker) = self.dependents.get_heap_size_with_tracker(tracker);
        let (roots, tracker) = self.roots.get_heap_size_with_tracker(tracker);
        let (projects, tracker) = self.projects.get_heap_size_with_tracker(tracker);
        let (agreed_roots, tracker) = self.agreed_roots.get_heap_size_with_tracker(tracker);
        let (selectors, tracker) = self.selectors.get_heap_size_with_tracker(tracker);
        let (membership, tracker) = self.membership.get_heap_size_with_tracker(tracker);
        let (selections, tracker) = rift_protocol::retained_map_material(
            &self.selections,
            tracker,
            |selection, tracker| {
                rift_protocol::retained_arc_material(
                    selection,
                    tracker,
                    RootSelection::retained_size,
                )
            },
        );
        let (effective, tracker) =
            rift_protocol::retained_map_material(&self.effective, tracker, |options, tracker| {
                match options {
                    Some(options) => rift_protocol::retained_arc_material(
                        options,
                        tracker,
                        CompilerOptions::retained_size,
                    ),
                    None => (0, tracker),
                }
            });
        let (parsed, tracker) =
            rift_protocol::retained_map_material(&self.parsed, tracker, |parsed, tracker| {
                rift_protocol::retained_arc_material(parsed, tracker, |parsed, tracker| {
                    match &parsed.config {
                        Some(config) => config.retained_size(tracker),
                        None => (0, tracker),
                    }
                })
            });
        let (programs, tracker) = self.programs.retained_size(tracker);
        (
            [
                configs,
                packages,
                identities,
                dependencies,
                roots,
                projects,
                agreed_roots,
                selectors,
                membership,
                selections,
                effective,
                parsed,
                programs,
            ]
            .into_iter()
            .fold(0_usize, usize::saturating_add),
            tracker,
        )
    }
}

fn loader(module: bool) -> Loader {
    if module {
        Loader::Module
    } else {
        Loader::CommonJs
    }
}

/// What the nearest folder above `path` states.
fn nearest<'folders, T>(folders: &'folders BTreeMap<String, T>, path: &str) -> Option<&'folders T> {
    path.rmatch_indices('/')
        .find_map(|(end, _)| folders.get(&path[..end]))
        .or_else(|| folders.get(""))
}

#[cfg(test)]
mod tests {
    use super::super::compiler_options::{CompilerOptions, ModuleOption, PackageLookup};
    use super::{Loader, ResolutionModes};
    use crate::PackageSource;
    use rift_core::ProjectPath;
    use rift_syntax::EcmaScriptModuleOption;
    use std::collections::{BTreeMap, BTreeSet};

    fn written(option: EcmaScriptModuleOption) -> ModuleOption {
        ModuleOption(Some(option))
    }

    #[test]
    fn equal_prefix_patterns_keep_jsonc_property_order() {
        let options = packages(
            r#"{ // preserve property order
            "compilerOptions":{"paths":{"tool/*z":["first/*"],"tool/*az":["second/*"]},},
        }"#,
        );
        assert_eq!(options.mapped("tool/az").paths, ["app/first/a"]);
        let options =
            packages(r#"{"compilerOptions":{"moduleResolution":"bundler","paths":false}}"#);
        assert_eq!(options.lookup, PackageLookup::Bundler);
    }

    #[test]
    fn named_references_select_files_and_inherit_selection_origins() {
        let files = [
            (
                "tsconfig.json",
                r#"{"files":[],"references":[{"path":"./app.json"},{"path":"./tests.json"}]}"#,
            ),
            (
                "base.json",
                r#"{"include":["src/**/*.ts"],"exclude":["src/skip/**"]}"#,
            ),
            (
                "app.json",
                r#"{"extends":"./base.json","compilerOptions":{"moduleResolution":"bundler"}}"#,
            ),
            (
                "tests.json",
                r#"{"files":["test.ts"],"compilerOptions":{"moduleResolution":"node16"}}"#,
            ),
            (
                "web/jsconfig.json",
                r#"{"include":["lib"],"compilerOptions":{"moduleResolution":"node10"}}"#,
            ),
        ];
        let paths = files.map(|(path, _)| ProjectPath::new(path).expect("path"));
        let modes = ResolutionModes::captured(
            paths
                .iter()
                .zip(files)
                .map(|(path, (_, text))| PackageSource::new(path, text)),
        );
        assert_eq!(modes.package_lookup("src/main.ts"), PackageLookup::Bundler);
        assert_eq!(
            modes.package_lookup("src/skip/main.ts"),
            PackageLookup::Unstated
        );
        assert_eq!(modes.package_lookup("test.ts"), PackageLookup::Node);
        assert_eq!(modes.package_lookup("other.ts"), PackageLookup::Unstated);
        assert_eq!(
            modes.package_lookup("web/lib/main.js"),
            PackageLookup::Folders
        );
        assert!(modes.owns("web/main.js"));
        assert_eq!(modes.package_lookup("web/main.js"), PackageLookup::Folders);
    }

    #[test]
    fn configurations_share_parses_and_only_changed_bases_are_parsed_again() {
        let paths = [
            "base.json",
            "left/tsconfig.json",
            "right/tsconfig.json",
            "other/tsconfig.json",
        ]
        .map(|path| ProjectPath::new(path).expect("path"));
        let first = [
            r#"{"compilerOptions":{"moduleResolution":"node16"}}"#,
            r#"{"extends":"../base.json"}"#,
            r#"{"extends":"../base.json"}"#,
            r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#,
        ];
        let build = |texts: [&str; 4], previous: Option<&ResolutionModes>| {
            let keys = texts.map(crate::test_capture::static_key);
            ResolutionModes::updated(
                paths
                    .iter()
                    .zip(texts)
                    .zip(&keys)
                    .map(|((path, text), key)| PackageSource::new(path, text).with_identity(key)),
                previous,
            )
        };
        super::CONFIG_PARSES.take();
        let before = build(first, None);
        assert_eq!(super::CONFIG_PARSES.take(), 4);
        let same = build(first, Some(&before));
        assert_eq!(super::CONFIG_PARSES.take(), 0);
        assert!(std::sync::Arc::ptr_eq(
            &before.parsed["base.json"],
            &same.parsed["base.json"]
        ));
        let mut texts = first;
        texts[0] = r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#;
        let after = build(texts, Some(&before));
        assert_eq!(super::CONFIG_PARSES.take(), 1);
        assert_eq!(after.package_lookup("left/main.ts"), PackageLookup::Bundler);
        assert_eq!(
            after.package_lookup("right/main.ts"),
            PackageLookup::Bundler
        );
        assert!(std::sync::Arc::ptr_eq(
            &before.parsed["other/tsconfig.json"],
            &after.parsed["other/tsconfig.json"]
        ));
        assert_eq!(after.configs, build(texts, None).configs);
    }

    #[test]
    fn compiler_options_1738_decode_modes_case_insensitively() {
        use EcmaScriptModuleOption::{Bundler, Node16, Node18, Node20, NodeNext};
        for (value, expected) in [
            ("Node16", written(Node16)),
            ("NODE18", written(Node18)),
            ("node20", written(Node20)),
            ("nOdEnExT", written(NodeNext)),
            ("bundler", written(Bundler)),
            ("unknown", ModuleOption(None)),
        ] {
            let text = format!(r#"{{"moduleResolution":"{value}","module":"{value}"}}"#);
            let options: CompilerOptions = serde_json::from_str(&text).expect("options");
            assert_eq!(options.module_resolution, Some(expected));
            assert_eq!(options.module, Some(expected));
        }
    }

    /// The options of a `tsconfig.json` in the folder `app`, which can extend `base.json`.
    fn packages(text: &str) -> super::PackageOptions {
        let paths =
            ["base.json", "app/tsconfig.json"].map(|path| ProjectPath::new(path).expect("path"));
        let base = r#"{"compilerOptions":{"moduleResolution":"node10","baseUrl":"src",
            "customConditions":["source"],"paths":{"tool":["./tool.ts"]}}}"#;
        let sources = paths.iter().zip([base, text]);
        let modes =
            ResolutionModes::captured(sources.map(|(path, text)| PackageSource::new(path, text)));
        modes
            .package_options("app/main.ts")
            .expect("options")
            .clone()
    }

    #[test]
    fn the_module_options_say_how_a_package_is_looked_up() {
        for (options, expected) in [
            (r#"{"moduleResolution":"Bundler"}"#, PackageLookup::Bundler),
            (r#"{"moduleResolution":"node"}"#, PackageLookup::Folders),
            (r#"{"moduleResolution":"node10"}"#, PackageLookup::Folders),
            (r#"{"moduleResolution":"classic"}"#, PackageLookup::Nowhere),
            (r#"{"moduleResolution":"nodenext"}"#, PackageLookup::Node),
            (r#"{"module":"preserve"}"#, PackageLookup::Bundler),
            (r#"{"module":"ESNext"}"#, PackageLookup::Bundler),
            (r#"{"module":"commonjs"}"#, PackageLookup::Unstated),
            (r#"{"strict":true}"#, PackageLookup::Unstated),
            (
                r#"{"module":7,"moduleResolution":"bundler"}"#,
                PackageLookup::Bundler,
            ),
        ] {
            let text = format!(r#"{{"compilerOptions":{options}}}"#);
            assert_eq!(packages(&text).lookup, expected, "{options}");
        }
        // An option that a configuration outside the captured files can write is not known.
        let extending = r#"{"extends":"@tools/config","compilerOptions":{"module":"esnext"}}"#;
        assert_eq!(packages(extending).lookup, PackageLookup::Unstated);
    }

    #[test]
    fn inherited_paths_stay_with_the_folder_that_writes_them() {
        let inherited = packages(r#"{"extends":"../base.json"}"#);
        assert_eq!(inherited.lookup, PackageLookup::Folders);
        assert_eq!(inherited.conditions, ["source"]);
        let tool = inherited.mapped("tool");
        assert_eq!(
            (tool.paths, tool.is_exact),
            (vec!["src/tool.ts".to_owned()], true)
        );
        // Every other name is tried below `baseUrl`.
        let other = inherited.mapped("other/part");
        assert_eq!(other.paths, ["src/other/part"]);
        assert!(!other.is_exact);

        let own = packages(
            r#"{"extends":"../base.json","compilerOptions":{"baseUrl":".",
                "paths":{"@app/*":["lib/*","gen/*"],"@app/deep/*":["deep/*"]}}}"#,
        );
        assert_eq!(own.mapped("tool").paths, ["app/tool"]);
        // Only the longest matching pattern supplies paths.
        assert_eq!(own.mapped("@app/deep/x").paths[0], "app/deep/x");
        assert_eq!(own.mapped("@app/x").paths[..2], ["app/lib/x", "app/gen/x"]);

        let without_base = packages(r#"{"compilerOptions":{"paths":{"tool":["./tool.ts"]}}}"#);
        assert_eq!(without_base.mapped("tool").paths, ["app/tool.ts"]);
        assert_eq!(without_base.mapped("other").paths, Vec::<String>::new());
    }

    #[test]
    fn module_1738_node18_and_node20_select_node16_resolution() {
        let paths =
            ["package.json", "tsconfig.json"].map(|path| ProjectPath::new(path).expect("path"));
        for (options, expected) in [
            (r#"{"module":"node18"}"#, Loader::Module),
            (r#"{"module":"Node20"}"#, Loader::Module),
            (r#"{"module":"node16"}"#, Loader::Module),
            (
                r#"{"module":"node20","moduleResolution":"bundler"}"#,
                Loader::CommonJs,
            ),
            (r#"{"moduleResolution":"node20"}"#, Loader::CommonJs),
            (r#"{"module":"commonjs"}"#, Loader::CommonJs),
        ] {
            let config = format!(r#"{{"compilerOptions":{options}}}"#);
            let texts = [r#"{"type":"module"}"#, config.as_str()];
            let modes = ResolutionModes::captured(
                paths
                    .iter()
                    .zip(texts)
                    .map(|(path, text)| PackageSource::new(path, text)),
            );
            assert_eq!(modes.mode("main.ts"), expected, "{options}");
        }
    }

    #[test]
    fn configs_1738_below_node_modules_keep_the_program_mode() {
        let paths = [
            "package.json",
            "tsconfig.json",
            "node_modules/dep/package.json",
            "node_modules/dep/tsconfig.json",
            "packages/app/tsconfig.json",
        ]
        .map(|path| ProjectPath::new(path).expect("path"));
        let texts = [
            r#"{"type":"module"}"#,
            r#"{"compilerOptions":{"moduleResolution":"nodenext"}}"#,
            r#"{"type":"module"}"#,
            r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#,
            r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#,
        ];
        let modes = ResolutionModes::captured(
            paths
                .iter()
                .zip(texts)
                .map(|(path, text)| PackageSource::new(path, text)),
        );
        assert_eq!(modes.mode("node_modules/dep/main.ts"), Loader::Module);
        assert_eq!(modes.mode("node_modules/dep/lib/main.d.ts"), Loader::Module);
        assert_eq!(modes.mode("packages/app/main.ts"), Loader::CommonJs);
    }

    #[test]
    fn extends_1738_cycle_merges_both_configs() {
        let sources = std::collections::BTreeMap::from([
            (
                "a.json",
                r#"{"extends":"./b.json","compilerOptions":{"module":"nodenext"}}"#,
            ),
            (
                "b.json",
                r#"{"extends":"./a.json","compilerOptions":{"moduleResolution":"node16"}}"#,
            ),
        ]);
        let options = super::Config::read(
            "a.json",
            &sources,
            &mut BTreeSet::new(),
            &mut BTreeMap::new(),
        )
        .expect("cycle options");
        assert_eq!(
            options.module,
            Some(written(EcmaScriptModuleOption::NodeNext))
        );
        assert_eq!(
            options.module_resolution,
            Some(written(EcmaScriptModuleOption::Node16))
        );
    }

    #[test]
    fn extends_1738_diamond_reuses_shared_options() {
        let sources = std::collections::BTreeMap::from([
            (
                "tsconfig.json",
                r#"{"extends":["./left.json","./right.json"]}"#,
            ),
            (
                "left.json",
                r#"{"extends":"./base.json","compilerOptions":{"module":"commonjs"}}"#,
            ),
            (
                "right.json",
                r#"{"extends":"./base.json","compilerOptions":{"module":"nodenext"}}"#,
            ),
            (
                "base.json",
                r#"{"compilerOptions":{"moduleResolution":"node16"}}"#,
            ),
        ]);
        let mut memo = BTreeMap::new();
        let options =
            super::Config::read("tsconfig.json", &sources, &mut BTreeSet::new(), &mut memo)
                .expect("diamond options");
        assert_eq!(
            options.module,
            Some(written(EcmaScriptModuleOption::NodeNext))
        );
        assert_eq!(
            options.module_resolution,
            Some(written(EcmaScriptModuleOption::Node16))
        );
        assert_eq!(memo.len(), 4);
    }

    #[test]
    fn extends_1738_reads_scoped_packages_and_parent_paths() {
        for (extends, manifest, config) in [
            (
                "@scope/pkg",
                r#"{"tsconfig":"configs/base.json"}"#,
                "configs/base.json",
            ),
            (
                "@scope/pkg",
                r#"{"exports":{".":{"import":"./wrong.json","require":"./configs/base.json"}},"tsconfig":"wrong.json"}"#,
                "configs/base.json",
            ),
            (
                "@scope/pkg/base",
                r#"{"exports":{"./*":"./configs/*.json"}}"#,
                "configs/base.json",
            ),
            ("@scope/pkg", "{}", "tsconfig.json"),
            ("../base", "{}", "unused.json"),
        ] {
            let files = [
                ("package.json".to_owned(), r#"{"type":"module"}"#.to_owned()),
                (
                    "child/tsconfig.json".to_owned(),
                    format!(r#"{{"extends":"{extends}"}}"#),
                ),
                (
                    "base.json".to_owned(),
                    r#"{"compilerOptions":{"moduleResolution":"nodenext"}}"#.to_owned(),
                ),
                (
                    "node_modules/@scope/pkg/package.json".to_owned(),
                    manifest.to_owned(),
                ),
                (
                    format!("node_modules/@scope/pkg/{config}"),
                    r#"{"compilerOptions":{"moduleResolution":"node16"}}"#.to_owned(),
                ),
                (
                    "node_modules/@scope/pkg/wrong.json".to_owned(),
                    r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#.to_owned(),
                ),
            ];
            let paths = files
                .each_ref()
                .map(|(path, _)| ProjectPath::new(path).expect("path"));
            let modes = ResolutionModes::captured(
                paths
                    .iter()
                    .zip(&files)
                    .map(|(path, (_, text))| PackageSource::new(path, text)),
            );
            assert_eq!(
                modes.mode("child/main.ts"),
                Loader::Module,
                "{extends}: {manifest}"
            );
        }
    }

    #[test]
    fn extends_takes_no_configuration_from_a_target_past_the_path_bound() {
        let paths = [
            "package.json",
            "tsconfig.json",
            "node_modules/pkg/package.json",
            "node_modules/pkg/configs/base.json",
        ]
        .map(|path| ProjectPath::new(path).expect("path"));
        let long = "a".repeat(100_000);
        let stars = "*".repeat(100_000);
        for (name, target, expected) in [
            ("base", "./configs/*.json", Loader::Module),
            (
                long.as_str(),
                format!("./{stars}.json").as_str(),
                Loader::CommonJs,
            ),
        ] {
            let config = format!(r#"{{"extends":"pkg/{name}"}}"#);
            let manifest = format!(r#"{{"exports":{{"./*":"{target}"}}}}"#);
            let texts = [
                r#"{"type":"module"}"#,
                config.as_str(),
                manifest.as_str(),
                r#"{"compilerOptions":{"moduleResolution":"node16"}}"#,
            ];
            let modes = ResolutionModes::captured(
                paths
                    .iter()
                    .zip(texts)
                    .map(|(path, text)| PackageSource::new(path, text)),
            );
            assert_eq!(modes.mode("main.ts"), expected, "{} bytes", name.len());
        }
    }

    #[test]
    fn inherited_1738_jsonc_options_keep_typescript_precedence() {
        let paths = ["package.json", "base.json", "other.json", "tsconfig.json"]
            .map(|path| ProjectPath::new(path).expect("path"));
        for (config, expected) in [
            (r#"{"extends":"./base"}"#, Loader::Module),
            (
                r#"{"compilerOptions":{"module":"NoDeNeXt"}}"#,
                Loader::Module,
            ),
            (
                r#"{"extends":"./base.json","compilerOptions":{"moduleResolution":"unknown","module":"NodeNext"}}"#,
                Loader::CommonJs,
            ),
            (
                r#"{"extends":["./other.json","./base.json"]}"#,
                Loader::Module,
            ),
            (
                r#"{"extends":["./base.json","./other.json"]}"#,
                Loader::CommonJs,
            ),
            (
                r#"{"extends":"./base.json","compilerOptions":{"moduleResolution":"bundler"}}"#,
                Loader::CommonJs,
            ),
            (
                r#"{"extends":"./base.json","compilerOptions":{"module":"commonjs"}}"#,
                Loader::Module,
            ),
            (
                r#"{"extends":"./missing.json","compilerOptions":{"moduleResolution":"node16"}}"#,
                Loader::Module,
            ),
        ] {
            let texts = [
                r#"{"type":"module"}"#,
                "{ // inherited mode\n \"compilerOptions\": {\"moduleResolution\": \"node16\",}, \"paths\": [1,], }",
                r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#,
                config,
            ];
            let modes = ResolutionModes::captured(
                paths
                    .iter()
                    .zip(texts)
                    .map(|(path, text)| PackageSource::new(path, text)),
            );
            assert_eq!(modes.mode("main.ts"), expected, "{config}");
            assert_eq!(modes.mode("main.cts"), Loader::CommonJs);
        }
    }
    #[test]
    fn trailing_commas_keep_the_other_compiler_options() {
        let text = r#"{"compilerOptions":{"module":"nodenext","lib":["ES2022",]}}"#;
        assert_eq!(packages(text).lookup, PackageLookup::Node);
    }

    #[test]
    fn unreadable_fields_keep_the_other_compiler_options() {
        let text = r#"{"compilerOptions":{"module":"nodenext"},"include":"src"}"#;
        assert_eq!(packages(text).lookup, PackageLookup::Node);
    }
    #[test]
    fn parent_typescript_configuration_selects_files_below_jsconfig() {
        let paths = ["tsconfig.json", "web/jsconfig.json"]
            .map(|path| ProjectPath::new(path).expect("path"));
        let texts = [
            r#"{"include":["web/**/*.ts"],"compilerOptions":{"moduleResolution":"node16"}}"#,
            r#"{"compilerOptions":{"moduleResolution":"bundler"}}"#,
        ];
        let modes = ResolutionModes::captured(
            paths
                .iter()
                .zip(texts)
                .map(|(path, text)| PackageSource::new(path, text)),
        );
        assert_eq!(modes.package_lookup("web/main.ts"), PackageLookup::Node);
        assert_eq!(modes.package_lookup("web/main.js"), PackageLookup::Bundler);
    }
}
