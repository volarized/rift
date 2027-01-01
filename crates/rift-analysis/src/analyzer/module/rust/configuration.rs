//! Evaluates Cargo default features and target predicates for conditional Rust items.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use rift_core::ProjectPath;
use rift_protocol::identity::SymbolNamespace;
use rift_syntax::{ByteRange, RustAttribute};
use serde::Deserialize;

use super::macros::{Condition, configured_with_flags, tokens};
use super::manifests::{CargoManifest, CargoManifests};
use crate::{ModulePlacementInput, RustTarget};

pub(crate) fn valid_flags(flags: &[&str]) -> bool {
    flags.iter().all(|flag| {
        let Some(tokens) = tokens(flag) else {
            return false;
        };
        if tokens.concat() != *flag {
            return false;
        }
        match tokens.as_slice() {
            [name] => super::crate_name_is_valid(name),
            [name, "=", value] => {
                super::crate_name_is_valid(name)
                    && value.starts_with('"')
                    && value.ends_with('"')
                    && !value.contains('\\')
            }
            _ => false,
        }
    })
}

/// A condition has to hold in one build throughout the enclosing items.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Admission {
    pub(crate) normal: Option<bool>,
    pub(crate) test: Option<bool>,
}

impl Admission {
    pub(crate) const fn both(value: Option<bool>) -> Self {
        Self {
            normal: value,
            test: value,
        }
    }

    pub(crate) fn inside(self, outer: Self) -> Self {
        Self {
            normal: and(self.normal, outer.normal),
            test: and(self.test, outer.test),
        }
    }

    pub(super) fn either(self, other: Self) -> Self {
        let join = |a: Option<bool>, b: Option<bool>| match (a, b) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        };
        Self {
            normal: join(self.normal, other.normal),
            test: join(self.test, other.test),
        }
    }

    pub(crate) fn admitted(self) -> Option<bool> {
        if self.test == Some(true) {
            Some(true)
        } else {
            self.normal
        }
    }

    pub(crate) fn test_only(self) -> bool {
        self.normal != Some(true) && self.test == Some(true)
    }
}

#[derive(Clone, Copy)]
enum Build {
    Package,
    Project,
    Test,
}

#[derive(Clone)]
pub(crate) struct Configurations<'input> {
    pub(crate) assumed: Option<Arc<Requirements>>,
    package: Option<String>,
    walks: Arc<BTreeMap<usize, String>>,
    pub(super) primary: Arc<BTreeMap<String, String>>,
    build: Build,
    manifests: Arc<CargoManifests>,
    captured: Option<(&'input str, Arc<BTreeSet<&'input str>>)>,
    target: Option<RustTarget>,
    depth: usize,
}

#[derive(Clone, Copy)]
pub(crate) struct Configuration<'input> {
    assumed: Option<&'input Requirements>,
    build: Build,
    features: Option<&'input Features>,
    registry_cfg_if: bool,
    standard_crate: bool,
    global_paths_are_crate_rooted: bool,
    flags: Option<&'input BTreeSet<&'input str>>,
    target: Option<RustTarget>,
    depth: usize,
}

#[derive(Default, Deserialize)]
struct Manifest {
    package: Option<toml::Table>,
    #[serde(default)]
    features: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    dependencies: toml::Table,
    #[serde(default)]
    target: toml::Table,
    patch: Option<toml::Table>,
    replace: Option<toml::Table>,
}

/// What a package manifest decides for the conditional items of its files.
#[derive(Debug, PartialEq)]
pub(super) struct ManifestConfiguration {
    features: Features,
    registry_cfg_if: bool,
    standard_crate: bool,
    /// Whether a path's leading `::` names the crate root, as edition 2015 reads it.
    global_paths_are_crate_rooted: bool,
}

impl ManifestConfiguration {
    /// The configuration of the package manifest `metadata` in `directory`, with its
    /// edition resolved against `manifests`.
    fn new(
        namespace: &SymbolNamespace,
        directory: &str,
        metadata: Manifest,
        manifests: &CargoManifests,
    ) -> Self {
        let package = metadata.package.as_ref();
        // The ancestor walk removes one path segment per step, under the source path bound.
        let (workspace, edition) = package
            .map(|package| {
                Configurations::workspace_edition(directory, package, manifests, &mut || {})
            })
            .unwrap_or_default();
        let project = namespace.is_local()
            && workspace.is_none_or(|(root, _)| {
                manifests
                    .at(root)
                    .and_then(CargoManifest::table)
                    .is_some_and(|table| {
                        !table.contains_key("patch") && !table.contains_key("replace")
                    })
            });
        let registry_cfg_if = (project
            || matches!(
                namespace,
                SymbolNamespace::Package { manager, registry, .. }
                    if manager == "cargo" && registry == "crates.io"
            ))
            && metadata.registry_cfg_if(edition);
        // Cargo reads a manifest that names no edition as edition 2015.
        let global_paths_are_crate_rooted = package
            .is_some_and(|package| !package.contains_key("edition"))
            || edition == Some("2015");
        let standard_crate = metadata.standard_crate();
        Self {
            features: Features::new(metadata.declared_features()),
            registry_cfg_if,
            standard_crate,
            global_paths_are_crate_rooted,
        }
    }

    pub(super) fn heap_bytes(&self) -> usize {
        let names = self
            .features
            .declared
            .iter()
            .flat_map(|(name, enabled)| std::iter::once(name).chain(enabled))
            .chain(&self.features.enabled);
        names
            .map(|name| size_of::<String>().saturating_add(name.len()))
            .fold(0, usize::saturating_add)
    }
}

/// The configuration of each folder with a package among `manifests`; `None` where the
/// manifest cannot be read. A package keeps the one of `previous` when its own manifest
/// and every manifest with a `[workspace]` are the held ones.
pub(super) fn package_configurations(
    namespace: &SymbolNamespace,
    manifests: &CargoManifests,
    previous: Option<&CargoManifests>,
) -> BTreeMap<String, Option<Arc<ManifestConfiguration>>> {
    let workspaces = |manifests: &CargoManifests| {
        manifests
            .iter()
            .filter(|manifest| manifest.declares_workspace())
            .map(|manifest| manifest.directory().to_owned())
            .collect::<BTreeSet<_>>()
    };
    let current = workspaces(manifests);
    let previous = previous.filter(|previous| {
        workspaces(previous) == current
            && current
                .iter()
                .all(|directory| manifests.shares(previous, directory))
    });
    let mut configurations = BTreeMap::new();
    for manifest in manifests.iter() {
        let directory = manifest.directory();
        if let Some(previous) = previous.filter(|held| manifests.shares(held, directory)) {
            if let Some(held) = previous.configurations().get(directory) {
                configurations.insert(directory.to_owned(), held.clone());
            }
            continue;
        }
        let metadata = Manifest::read(manifest);
        // A manifest without a package configures no file.
        if metadata
            .as_ref()
            .is_some_and(|metadata| metadata.package.is_none())
        {
            continue;
        }
        let configuration = metadata.map(|metadata| {
            Arc::new(ManifestConfiguration::new(
                namespace, directory, metadata, manifests,
            ))
        });
        configurations.insert(directory.to_owned(), configuration);
    }
    configurations
}

impl Manifest {
    fn read(manifest: &CargoManifest) -> Option<Self> {
        Self::deserialize(toml::Value::Table(manifest.table()?.clone())).ok()
    }

    /// The direct, unmodified crates.io cfg-if 1.x dependency under the extern prelude of
    /// a package of `edition`, the one it selects or inherits.
    fn registry_cfg_if(&self, edition: Option<&str>) -> bool {
        if !matches!(edition, Some("2018" | "2021" | "2024"))
            || self.patch.is_some()
            || self.replace.is_some()
            || self.target.values().any(|target| {
                target
                    .get("dependencies")
                    .and_then(|dependencies| dependencies.get("cfg-if"))
                    .is_some()
            })
        {
            return false;
        }
        let version = match self.dependencies.get("cfg-if") {
            Some(toml::Value::String(version)) => version,
            Some(toml::Value::Table(dependency)) if dependency.len() == 1 => {
                let Some(version) = dependency.get("version").and_then(toml::Value::as_str) else {
                    return false;
                };
                version
            }
            _ => return false,
        };
        semver::VersionReq::parse(version).is_ok_and(|requirement| {
            matches!(requirement.comparators.as_slice(), [comparator]
            if comparator.major == 1 && comparator.pre.is_empty()
                && matches!(
                    comparator.op,
                    semver::Op::Exact | semver::Op::Caret | semver::Op::Tilde | semver::Op::Wildcard
                ))
        })
    }

    /// Whether no dependency takes the extern prelude name `std`, so it stays the
    /// standard library.
    fn standard_crate(&self) -> bool {
        let free = |dependencies: Option<&toml::Value>| {
            dependencies.is_none_or(|dependencies| {
                dependencies
                    .as_table()
                    .is_some_and(|dependencies| !dependencies.contains_key("std"))
            })
        };
        !self.dependencies.contains_key("std")
            && self
                .target
                .values()
                .all(|target| free(target.get("dependencies")))
    }

    /// Declared features plus the implicit feature of each optional dependency that no
    /// feature names with `dep:`, as Cargo defines them.
    fn declared_features(self) -> BTreeMap<String, Vec<String>> {
        let mut features = self.features;
        let targets = self
            .target
            .values()
            .filter_map(|target| target.get("dependencies")?.as_table());
        let optional = std::iter::once(&self.dependencies)
            .chain(targets)
            .flat_map(|dependencies| dependencies.iter())
            .filter(|(_, dependency)| {
                dependency
                    .get("optional")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false)
            })
            .map(|(name, _)| name.clone())
            .collect::<BTreeSet<_>>();
        for name in &optional {
            let explicit = format!("dep:{name}");
            if features.values().flatten().any(|value| *value == explicit) {
                continue;
            }
            features
                .entry(name.clone())
                .or_insert_with(|| vec![explicit]);
        }
        // A dependency feature enables an optional dependency's feature; `name?/feature`
        // does not enable the dependency.
        let declared = features.keys().cloned().collect::<BTreeSet<_>>();
        for dependencies in features.values_mut() {
            let enabled = dependencies
                .iter()
                .filter_map(|value| value.split_once('/'))
                .filter(|(name, feature)| {
                    !feature.is_empty() && optional.contains(*name) && declared.contains(*name)
                })
                .map(|(name, _)| name.to_owned())
                .collect::<Vec<_>>();
            dependencies.extend(enabled);
        }
        features
    }
}

#[derive(Debug, PartialEq)]
struct Features {
    declared: BTreeMap<String, Vec<String>>,
    enabled: BTreeSet<String>,
}

impl Features {
    fn new(declared: BTreeMap<String, Vec<String>>) -> Self {
        let mut enabled = BTreeSet::new();
        let mut pending = vec!["default".to_owned()];
        // Each declared feature is visited once; manifest bytes bound the graph.
        while let Some(name) = pending.pop() {
            let Some(dependencies) = declared.get(&name) else {
                continue;
            };
            if enabled.insert(name) {
                pending.extend(
                    dependencies
                        .iter()
                        .filter(|name| declared.contains_key(*name))
                        .cloned(),
                );
            }
        }
        Self { declared, enabled }
    }

    fn contains(&self, literal: &str) -> Option<bool> {
        let name = literal.strip_prefix('"')?.strip_suffix('"')?;
        if name.contains('\\') || !self.declared.contains_key(name) {
            return None;
        }
        Some(self.enabled.contains(name))
    }
}

impl<'input> Configurations<'input> {
    pub(crate) fn new(input: &ModulePlacementInput<'input>) -> Self {
        let captured = input.rust_configuration().map(|(manifest, flags)| {
            let parent = manifest
                .as_str()
                .rsplit_once('/')
                .map_or("", |(parent, _)| parent);
            (parent, Arc::new(flags.iter().copied().collect()))
        });
        Self {
            assumed: None,
            package: None,
            walks: Arc::default(),
            primary: Arc::default(),
            build: if input.namespace().is_local() {
                Build::Project
            } else {
                Build::Package
            },
            manifests: input.cargo_manifests(),
            captured,
            target: input.rust_target(),
            depth: input.syntax().syntax_depth_max(),
        }
    }

    /// The walk ordinal stays with every child, even when two Cargo
    /// targets have the same crate name.
    pub(super) fn register(&mut self, walk: usize, directory: &str) {
        Arc::make_mut(&mut self.walks).insert(walk, directory.to_owned());
    }

    pub(super) fn for_walk(&self, walk: usize) -> Self {
        Self {
            package: self.walks.get(&walk).cloned(),
            ..self.clone()
        }
    }

    pub(super) fn in_package(&self, package: &str) -> Self {
        Self {
            package: Some(package.to_owned()),
            ..self.clone()
        }
    }

    pub(super) fn package(&self) -> Option<&str> {
        self.package.as_deref()
    }

    pub(crate) fn file(&self, path: &str) -> Configuration<'_> {
        self.for_file(path, None)
    }

    /// A placed file belongs to its compiling package, even when its source
    /// is under a different manifest. Unplaced sources start in their folder.
    pub(crate) fn lookup_directory<'a>(path: &'a str, package: Option<&'a str>) -> &'a str {
        package.unwrap_or_else(|| path.rsplit_once('/').map_or("", |(parent, _)| parent))
    }

    pub(crate) fn for_file(&self, path: &str, package: Option<&str>) -> Configuration<'_> {
        let package = package
            .or_else(|| self.package())
            .or_else(|| self.primary.get(path).map(String::as_str));
        let mut directory = Self::lookup_directory(path, package);
        // Each lookup removes one path segment, under the source path bound.
        loop {
            if let Some(configuration) = self.manifests.configurations().get(directory) {
                let configuration = configuration.as_deref();
                return Configuration {
                    assumed: self.assumed.as_deref(),
                    build: self.build,
                    features: configuration.map(|configuration| &configuration.features),
                    registry_cfg_if: configuration
                        .is_some_and(|configuration| configuration.registry_cfg_if),
                    standard_crate: configuration
                        .is_some_and(|configuration| configuration.standard_crate),
                    global_paths_are_crate_rooted: configuration
                        .is_some_and(|configuration| configuration.global_paths_are_crate_rooted),
                    flags: self
                        .captured
                        .as_ref()
                        .filter(|(parent, _)| *parent == directory)
                        .map(|(_, flags)| flags.as_ref()),
                    target: self.target,
                    depth: self.depth,
                };
            }
            if directory.is_empty() {
                return Configuration {
                    assumed: self.assumed.as_deref(),
                    build: self.build,
                    features: None,
                    registry_cfg_if: false,
                    standard_crate: false,
                    global_paths_are_crate_rooted: false,
                    flags: None,
                    target: self.target,
                    depth: self.depth,
                };
            }
            directory = directory.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    }

    /// The workspace of the package manifest in `directory`, as its directory and its
    /// `[workspace]` table, with the edition `package` selects. The workspace is the one
    /// `package.workspace` names, else the nearest manifest at or above `directory` that
    /// declares one. `edition.workspace = true` takes its `[workspace.package]` edition, as
    /// Cargo resolves it. `charge` bounds the walk.
    pub(crate) fn workspace_edition<'a>(
        directory: &'a str,
        package: &'a toml::Table,
        manifests: &'a CargoManifests,
        charge: &mut impl FnMut(),
    ) -> (Option<(&'a str, &'a toml::Value)>, Option<&'a str>) {
        let workspace = workspace(directory, package, manifests, charge);
        let edition = package.get("edition").and_then(|edition| {
            if edition.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                workspace?.1.get("package")?.get("edition")?.as_str()
            } else {
                edition.as_str()
            }
        });
        (workspace, edition)
    }

    /// The project directory `relative` names from the directory `parent`, or `None` when
    /// it leaves the project or `charge` stops the walk.
    pub(crate) fn checked_directory(
        parent: &str,
        relative: &str,
        charge: &mut impl FnMut(),
    ) -> Option<ProjectPath> {
        if relative.is_empty() || relative.starts_with('/') || relative.contains('\\') {
            return None;
        }
        let mut segments = parent
            .split('/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        for part in relative.split('/') {
            charge();
            match part {
                "." | "" => {}
                ".." => {
                    segments.pop()?;
                }
                name => segments.push(name),
            }
        }
        ProjectPath::new(segments.join("/")).ok()
    }
}

/// The directory and `[workspace]` table of the workspace a package manifest in `directory`
/// belongs to: the one `package.workspace` names, else the nearest one at or above it.
fn workspace<'a>(
    directory: &'a str,
    package: &toml::Table,
    manifests: &'a CargoManifests,
    charge: &mut impl FnMut(),
) -> Option<(&'a str, &'a toml::Value)> {
    if let Some(relative) = package.get("workspace") {
        let path = Configurations::checked_directory(directory, relative.as_str()?, charge)?;
        let manifest = manifests.at(path.as_str())?;
        return Some((manifest.directory(), manifest.table()?.get("workspace")?));
    }
    let mut ancestor = directory;
    loop {
        charge();
        if let Some(workspace) = manifests
            .at(ancestor)
            .and_then(|manifest| manifest.table()?.get("workspace"))
        {
            return Some((ancestor, workspace));
        }
        if ancestor.is_empty() {
            return None;
        }
        ancestor = ancestor.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
}

pub(super) enum SelectedModulePath {
    Default,
    Literal(String),
}

impl Configuration<'_> {
    /// Whether the package depends on the crates.io cfg-if 1.x crate under its extern
    /// prelude name, so that `cfg_if::cfg_if` names that crate's conditional item chain.
    pub(super) const fn registry_cfg_if(&self) -> bool {
        self.registry_cfg_if
    }

    /// Whether the manifest leaves the extern prelude name `std` to the standard library.
    pub(super) const fn standard_crate(&self) -> bool {
        self.standard_crate
    }

    /// Whether a path's leading `::` names the crate root, as the package's edition 2015
    /// reads it; later editions name an extern crate there.
    pub(super) const fn global_paths_are_crate_rooted(&self) -> bool {
        self.global_paths_are_crate_rooted
    }

    pub(super) fn module_path(
        &self,
        source: &str,
        attributes: &[ByteRange],
    ) -> Option<SelectedModulePath> {
        let mut path = None;
        for &range in attributes {
            let source = super::macros::text_range(source, range)?;
            let tokens = tokens(source)?;
            let ["#", "[", attribute @ .., "]"] = tokens.as_slice() else {
                return None;
            };
            self.path_attribute(attribute, self.depth, &mut path)?;
        }
        Some(path.map_or(SelectedModulePath::Default, SelectedModulePath::Literal))
    }

    fn path_attribute(
        &self,
        input: &[&str],
        depth: usize,
        path: &mut Option<String>,
    ) -> Option<()> {
        let depth = depth.checked_sub(1)?;
        match input {
            [RustAttribute::PATH, "=", literal] if path.is_none() => {
                let content = literal.strip_prefix('"')?.strip_suffix('"')?;
                rift_syntax::RustModulePath::is_source_path(content).then_some(())?;
                *path = Some(content.to_owned());
            }
            [RustAttribute::CFG_ATTR, "(", body @ .., ")"] => {
                let parts = split(body)?;
                let (predicate, nested) = parts.split_first()?;
                if nested.is_empty() {
                    return None;
                }
                if self.predicate(predicate, depth)? {
                    for attribute in nested {
                        self.path_attribute(attribute, depth, path)?;
                    }
                }
            }
            _ if module_attribute(input) => {}
            _ => return None,
        }
        Some(())
    }

    pub(crate) fn admitted(
        &self,
        facts: &rift_syntax::SyntaxFacts,
        source: &str,
        range: rift_syntax::ByteRange,
    ) -> Option<bool> {
        self.admission(facts, source, range).admitted()
    }

    pub(super) fn admission(
        &self,
        facts: &rift_syntax::SyntaxFacts,
        source: &str,
        range: ByteRange,
    ) -> Admission {
        let Some(facts) = facts.static_facts() else {
            return Admission::both(Some(true));
        };
        let mut admitted = Admission::both(Some(true));
        for item in facts.conditional_items() {
            if item.range.start < range.end && range.start < item.range.end {
                let attribute = usize::try_from(item.attribute.start)
                    .ok()
                    .zip(usize::try_from(item.attribute.end).ok())
                    .and_then(|(start, end)| source.get(start..end));
                let item = attribute
                    .map(|text| self.readings(text))
                    .unwrap_or_default();
                admitted = item.inside(admitted);
            }
        }
        admitted
    }

    pub(crate) fn readings(&self, source: &str) -> Admission {
        let normal = self.attribute(source);
        let mut state =
            if matches!(self.build, Build::Project) && source.contains(RustAttribute::TEST) {
                let build = Self {
                    build: Build::Test,
                    ..*self
                };
                Admission {
                    normal,
                    test: build.attribute(source),
                }
            } else {
                Admission::both(normal)
            };
        if let Some(assumed) = self.assumed {
            let mut gate = Requirements::default();
            gate.add(source);
            assumed.apply(&gate, &mut state);
        }
        state
    }

    pub(super) fn conditions(&self, predicate: &[&str]) -> Admission {
        let normal = self.condition(predicate);
        if matches!(self.build, Build::Project) && predicate.contains(&RustAttribute::TEST) {
            let build = Self {
                build: Build::Test,
                ..*self
            };
            Admission {
                normal,
                test: build.condition(predicate),
            }
        } else {
            Admission::both(normal)
        }
    }

    pub(crate) fn attribute(&self, source: &str) -> Option<bool> {
        let tokens = tokens(source)?;
        let (["#", "[", value @ .., "]"] | ["#", "!", "[", value @ .., "]"]) = tokens.as_slice()
        else {
            return None;
        };
        self.value(value, self.depth)
    }

    /// The value of one `cfg` predicate under this configuration, unknown when unsure.
    pub(crate) fn condition(&self, predicate: &[&str]) -> Option<bool> {
        self.predicate(predicate, self.depth)
    }

    fn predicate(&self, input: &[&str], depth: usize) -> Option<bool> {
        // Only a project has a second reading with the test predicate set.
        // Complete captured flags decide only the build they were supplied for.
        // Otherwise the selected target decides its own predicates and custom flags
        // remain unknown.
        match configured_with_flags(
            input,
            true,
            depth,
            &|literal| self.features.as_ref()?.contains(literal),
            &|atom| {
                if matches!(self.build, Build::Test) && atom == [RustAttribute::TEST] {
                    return Some(true);
                }
                if atom.iter().any(|token| token.contains('\\')) {
                    return None;
                }
                match self.flags {
                    Some(flags) => Some(flags.contains(atom.concat().as_str())),
                    None => self.target?.predicate(atom),
                }
            },
        )? {
            Condition::Known(value) => Some(value),
            Condition::Unknown => None,
        }
    }

    fn value(&self, input: &[&str], depth: usize) -> Option<bool> {
        if depth == 0 {
            return None;
        }
        match input {
            [RustAttribute::CFG, "(", predicate @ .., ")"] => self.predicate(predicate, depth - 1),
            [RustAttribute::CFG_ATTR, "(", body @ .., ")"] => {
                let parts = split(body)?;
                let (predicate, attributes) = parts.split_first()?;
                if attributes.is_empty() {
                    return None;
                }
                let condition = self.predicate(predicate, depth - 1);
                if condition == Some(false) {
                    return Some(true);
                }
                let mut presence = Some(true);
                for attribute in attributes {
                    presence = and(presence, self.value(attribute, depth - 1));
                }
                match (condition, presence) {
                    (_, Some(true)) => Some(true),
                    (Some(true), presence) => presence,
                    _ => None,
                }
            }
            _ => Some(true),
        }
    }
}

fn and(left: Option<bool>, right: Option<bool>) -> Option<bool> {
    match (left, right) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

/// Whether `input`, the contents of one attribute, leaves a plain `mod` item where it is:
/// a `cfg`, lint, documentation or deprecation attribute.
pub(super) fn module_attribute(input: &[&str]) -> bool {
    matches!(
        input,
        [
            RustAttribute::CFG
                | RustAttribute::ALLOW
                | RustAttribute::EXPECT
                | RustAttribute::WARN
                | RustAttribute::DENY
                | RustAttribute::FORBID
                | RustAttribute::DOC
                | RustAttribute::DEPRECATED,
            ..,
        ]
    )
}

pub(super) fn split<'tokens, 'source>(
    input: &'tokens [&'source str],
) -> Option<Vec<&'tokens [&'source str]>> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut depth = 0_usize;
    for (index, token) in input.iter().enumerate() {
        match *token {
            "(" => depth = depth.checked_add(1)?,
            ")" => depth = depth.checked_sub(1)?,
            "," if depth == 0 => {
                if start == index {
                    return None;
                }
                parts.push(&input[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if depth != 0 {
        return None;
    }
    if start < input.len() {
        parts.push(&input[start..]);
    }
    Some(parts)
}

/// A cfg predicate in negation normal form. Share the parsed tree across
/// scopes, including all sites under one long disjunction.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Predicate {
    Atom(Arc<str>, bool),
    All(Arc<[Predicate]>),
    Any(Arc<[Predicate]>),
}

impl Predicate {
    fn parse(input: &[&str], inverted: bool, depth: usize) -> Option<Self> {
        let depth = depth.checked_sub(1)?;
        match input {
            ["not", "(", inner @ .., ")"] => Self::parse(inner, !inverted, depth),
            [op @ ("any" | "all"), "(", inner @ .., ")"] => {
                let mut parts = split(inner)?
                    .into_iter()
                    .map(|part| Self::parse(part, inverted, depth))
                    .collect::<Option<Vec<_>>>()?;
                parts.sort_unstable();
                parts.dedup();
                if parts.len() == 1 {
                    return parts.pop();
                }
                Some(if (*op == "all") == inverted {
                    Self::Any(parts.into())
                } else {
                    Self::All(parts.into())
                })
            }
            _ => Some(Self::Atom(input.concat().into(), inverted)),
        }
    }

    fn opposite(&self) -> Self {
        match self {
            Self::Atom(name, inverted) => Self::Atom(Arc::clone(name), !inverted),
            Self::All(parts) | Self::Any(parts) => {
                let mut terms = parts.iter().map(Self::opposite).collect::<Vec<_>>();
                terms.sort_unstable();
                if matches!(self, Self::All(_)) {
                    Self::Any(terms.into())
                } else {
                    Self::All(terms.into())
                }
            }
        }
    }

    fn excludes(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Atom(a, x), Self::Atom(b, y)) => a == b && x != y,
            (Self::All(parts), other) | (other, Self::All(parts)) => {
                parts.iter().any(|part| part.excludes(other))
            }
            (Self::Any(parts), other) | (other, Self::Any(parts)) => {
                !parts.is_empty() && parts.iter().all(|part| part.excludes(other))
            }
        }
    }

    fn implies(&self, target: &Self) -> bool {
        if self == target {
            return true;
        }
        match (self, target) {
            (_, Self::All(parts)) => parts.iter().all(|part| self.implies(part)),
            (Self::Any(parts), _) => {
                !parts.is_empty() && parts.iter().all(|part| part.implies(target))
            }
            (Self::All(parts), _) => parts.iter().any(|part| part.implies(target)),
            (_, Self::Any(parts)) => parts.iter().any(|part| self.implies(part)),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Requirements(BTreeSet<Predicate>);

impl Requirements {
    pub(crate) fn add(&mut self, attribute: &str) {
        let predicate = tokens(attribute)
            .and_then(|tokens| match tokens.as_slice() {
                ["#", "[", "cfg", "(", inner @ .., ")", "]"]
                | ["#", "!", "[", "cfg", "(", inner @ .., ")", "]"] => {
                    Predicate::parse(inner, false, 64)
                }
                _ => None,
            })
            .unwrap_or_else(|| Predicate::Atom(attribute.into(), false));
        let mut pending = vec![predicate];
        while let Some(part) = pending.pop() {
            if let Predicate::All(parts) = part {
                pending.extend(parts.iter().cloned());
            } else {
                self.0.insert(part);
            }
        }
    }

    fn requires(&self, target: &Predicate) -> bool {
        if self.0.contains(target) {
            return true;
        }
        match target {
            Predicate::Any(parts) if parts.iter().any(|part| self.requires(part)) => true,
            Predicate::All(parts) => parts.iter().all(|part| self.requires(part)),
            Predicate::Atom(..) => false,
            Predicate::Any(_) => self.0.iter().any(|source| source.implies(target)),
        }
    }

    /// Apply the same predicate to every placement while preserving build-specific exclusions.
    pub(crate) fn apply(&self, target: &Self, state: &mut Admission) {
        if self.incompatible(target) {
            *state = Admission::both(Some(false));
        } else if state.admitted() != Some(true) && self.implies(target) {
            if state.normal == state.test {
                *state = Admission::both(Some(true));
            } else {
                state.normal.get_or_insert(true);
                state.test.get_or_insert(true);
            }
        }
    }

    pub(crate) fn implies(&self, target: &Self) -> bool {
        target.0.iter().all(|part| self.requires(part))
    }

    pub(crate) fn incompatible(&self, target: &Self) -> bool {
        target.0.iter().any(|part| {
            if let Predicate::Atom(name, inverted) = part {
                return self
                    .0
                    .contains(&Predicate::Atom(Arc::clone(name), !*inverted))
                    || self
                        .0
                        .range(Predicate::Any(Arc::from([]))..)
                        .any(|p| p.excludes(part));
            }
            self.0.iter().any(|p| p.excludes(part)) || self.0.contains(&part.opposite())
        })
    }

    pub(crate) fn extend(&mut self, other: &Self) {
        self.0.extend(other.0.iter().cloned());
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::{Configuration, Features};
    use std::collections::BTreeMap;

    #[test]
    fn dependency_feature_enables_only_its_optional_dependency_feature() {
        let manifest: super::Manifest = toml::from_str(
            "[package]\nname='fixture'\nversion='0.1.0'\n\
             [dependencies]\nrenamed={package='other',version='1',optional=true}\n\
             weak={version='1',optional=true}\nrequired='1'\n\
             [features]\ndefault=['renamed/inner','weak?/inner','required/inner']\nrequired=[]\n",
        )
        .expect("manifest");
        let features = Features::new(manifest.declared_features());
        assert_eq!(features.contains("\"renamed\""), Some(true));
        assert_eq!(features.contains("\"weak\""), Some(false));
        assert_eq!(features.contains("\"required\""), Some(false));
    }

    #[test]
    fn test_rust_captured_configuration_stays_with_its_manifest() {
        let manifest = rift_core::ProjectPath::new("Cargo.toml").expect("manifest");
        let nested = rift_core::ProjectPath::new("nested/Cargo.toml").expect("nested manifest");
        let source = rift_core::ProjectPath::new("src/lib.rs").expect("source");
        let files = [crate::PackageSource::new(&source, "pub struct Item;")];
        let context = [
            crate::PackageSource::new(
                &manifest,
                "[package]\nname='fixture'\nversion='0.1.0'\n[features]\nstd=[]\n",
            ),
            crate::PackageSource::new(&nested, "[package]\nname='nested'\nversion='0.1.0'\n"),
        ];
        let language = rift_syntax::ShippedLanguage::Rust.language();
        let flags = ["custom", "feature=\"std\""];
        let input = crate::ModulePlacementInput::project(
            &rift_protocol::identity::SymbolNamespace::Local,
            &language,
            &files,
            &context,
            &[],
            crate::ExactPackageLimits::new(10, 65_536),
        )
        .expect("input")
        .with_rust_configuration(&manifest, &flags)
        .expect("flags");
        let configurations = super::Configurations::new(&input);
        for (path, attribute, expected) in [
            ("src/lib.rs", "#[cfg(custom)]", Some(true)),
            ("src/lib.rs", "#[cfg(feature=\"std\")]", Some(true)),
            ("src/lib.rs", "#[cfg(absent)]", Some(false)),
            ("nested/src/lib.rs", "#[cfg(custom)]", None),
            ("nested/src/lib.rs", "#[cfg(feature=\"std\")]", None),
            ("src/lib.rs", "#[cfg(key=\"a\\nb\")]", None),
            ("src/lib.rs", "#[cfg(not(custom = invalid))]", None),
        ] {
            assert_eq!(
                configurations.file(path).attribute(attribute),
                expected,
                "{path}: {attribute}"
            );
        }
    }

    #[test]
    fn test_rust_configuration_combines_known_defaults_and_unknown_flags() {
        let declared = BTreeMap::from([
            ("default".to_owned(), vec!["std".to_owned()]),
            ("std".to_owned(), vec![]),
            ("off".to_owned(), vec![]),
        ]);
        let features = Features::new(declared);
        let configuration = Configuration {
            assumed: None,
            build: super::Build::Project,
            features: Some(&features),
            registry_cfg_if: false,
            standard_crate: false,
            global_paths_are_crate_rooted: false,
            flags: None,
            target: Some(crate::RustTarget::PACKAGE),
            depth: 32,
        };
        let package = Configuration {
            build: super::Build::Package,
            ..configuration
        };
        let mut required = super::Requirements::default();
        required.add("#[cfg(loom)]");
        let projected = Configuration {
            assumed: Some(&required),
            ..configuration
        };
        assert_eq!(projected.readings("#[cfg(loom)]").admitted(), Some(true));
        assert_eq!(
            projected.readings("#[cfg(not(loom))]").admitted(),
            Some(false)
        );
        assert!(projected.readings("#[cfg(test)]").test_only());
        let test = configuration.readings("#[cfg(test)]");
        assert!(test.test_only());
        assert_eq!(package.readings("#[cfg(test)]").admitted(), Some(false));
        assert_eq!(
            test.inside(configuration.readings("#[cfg(not(test))]"))
                .admitted(),
            Some(false)
        );
        assert_eq!(
            test.inside(configuration.readings("#[cfg_attr(test, cfg(any()))]"))
                .admitted(),
            Some(false)
        );
        assert_eq!(
            configuration.readings("#[cfg(any(test, unknown))]").test,
            Some(true)
        );
        for (attribute, expected) in [
            ("#[cfg(feature=\"std\")]", Some(true)),
            ("#[cfg(feature=\"off\")]", Some(false)),
            ("#[cfg(unknown)]", None),
            ("#[cfg(all(unknown, feature=\"off\"))]", Some(false)),
            ("#[cfg(not(all(unknown, test)))]", Some(true)),
            ("#[cfg_attr(feature=\"std\", cfg(unknown))]", None),
            ("#[cfg_attr(feature=\"off\", cfg(unknown))]", Some(true)),
            ("#[cfg_attr(docsrs, doc(cfg(feature=\"std\")))]", Some(true)),
            ("#[cfg(any())]", Some(false)),
            ("#[cfg(all())]", Some(true)),
            ("#[cfg(unix)]", Some(true)),
            ("#[cfg(windows)]", Some(false)),
            ("#[cfg(any(windows, target_os = \"redox\"))]", Some(false)),
            (
                "#[cfg(all(feature=\"std\", target_family=\"unix\"))]",
                Some(true),
            ),
            ("#[cfg(not(target_os = \"emscripten\"))]", Some(true)),
            ("#[cfg(all(unix, unknown))]", None),
            ("#[cfg(any(unix, unknown))]", Some(true)),
            ("#[cfg(target_feature=\"sse2\")]", None),
            ("#[cfg(target_os = \"a\\nb\")]", None),
        ] {
            assert_eq!(configuration.attribute(attribute), expected, "{attribute}");
        }
    }
}
