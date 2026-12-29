//! The compiler options that decide which file a package specifier names.

use std::collections::BTreeMap;

use rift_syntax::{EcmaScriptModuleOption, ShippedLanguage};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::{EXPANDED_TARGET_BYTES_MAX, Loader, expanded_pattern, folder_path};

/// The key of `paths` that matches every specifier.
const EVERY_SPECIFIER: &str = "*";

/// How TypeScript looks for the file of a package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub(crate) enum PackageLookup {
    /// As Node does, by the module format of the importing file.
    Node,
    /// By `exports` and `imports`, as a bundler does.
    Bundler,
    /// By the folder of the package alone. `exports` and `imports` are not read.
    Folders,
    /// Nowhere in the project.
    Nowhere,
    /// The options do not say. Compiler versions differ in what they take instead.
    Unstated,
}

/// The options of one configuration, in part those it inherits.
#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub(super) struct CompilerOptions {
    #[serde(deserialize_with = "readable")]
    pub(super) module_resolution: Option<ModuleOption>,
    #[serde(deserialize_with = "readable")]
    pub(super) module: Option<ModuleOption>,
    #[serde(deserialize_with = "readable")]
    custom_conditions: Option<Vec<String>>,
    #[serde(deserialize_with = "readable")]
    base_url: Option<String>,
    #[serde(deserialize_with = "readable")]
    paths: Option<BTreeMap<String, Vec<String>>>,
    /// The folder of the configuration that writes `paths`.
    #[serde(skip)]
    paths_directory: String,
    /// Whether a configuration it extends is not among the captured files.
    #[serde(skip)]
    pub(super) has_unread_base: bool,
    /// Whether such a configuration can ask for the lookup of Node. One that is read after it
    /// and writes `module` or `moduleResolution` decides instead: TypeScript refuses the
    /// lookup of Node beside the `module` of another (TS5110).
    #[serde(skip)]
    pub(super) can_ask_for_node: bool,
}

/// A value of `module` or `moduleResolution`, or none for a value no option has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
pub(super) struct ModuleOption(pub(super) Option<EcmaScriptModuleOption>);

impl From<String> for ModuleOption {
    fn from(value: String) -> Self {
        Self(EcmaScriptModuleOption::parse(&value.to_ascii_lowercase()))
    }
}

/// An option with a value of another type counts as not written, and the others stay.
fn readable<'de, T: DeserializeOwned, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

impl CompilerOptions {
    /// The same options with the paths they write joined to `directory`, the folder of their
    /// configuration.
    pub(super) fn written_in(mut self, directory: &str) -> Self {
        self.base_url = self
            .base_url
            .and_then(|base_url| folder_path(directory, &base_url));
        directory.clone_into(&mut self.paths_directory);
        self
    }

    /// Takes over each option `other` writes.
    pub(super) fn merge(&mut self, other: Self) {
        if other.paths.is_some() {
            self.paths = other.paths;
            self.paths_directory = other.paths_directory;
        }
        let decides = other.module.is_some() || other.module_resolution.is_some();
        self.can_ask_for_node = other.can_ask_for_node || (self.can_ask_for_node && !decides);
        self.module_resolution = other.module_resolution.or(self.module_resolution);
        self.module = other.module.or(self.module);
        self.custom_conditions = other.custom_conditions.or(self.custom_conditions.take());
        self.base_url = other.base_url.or(self.base_url.take());
        self.has_unread_base |= other.has_unread_base;
    }

    /// The lookup of packages. An explicit `moduleResolution` decides. Otherwise `module`
    /// node16, node18 and node20 imply Node16 resolution, nodenext implies `NodeNext` and
    /// preserve implies `Bundler` (utilities.ts, `moduleResolution` computeValue).
    /// `moduleResolution` takes no node18 or node20 value.
    pub(super) fn lookup(&self) -> PackageLookup {
        use EcmaScriptModuleOption as Written;
        if let Some(ModuleOption(written)) = self.module_resolution {
            return match written {
                Some(Written::Node16 | Written::NodeNext) => PackageLookup::Node,
                Some(Written::Bundler) => PackageLookup::Bundler,
                Some(Written::Node | Written::Node10) => PackageLookup::Folders,
                Some(Written::Classic) => PackageLookup::Nowhere,
                _ => PackageLookup::Unstated,
            };
        }
        match self.module {
            Some(ModuleOption(Some(
                Written::Node16 | Written::Node18 | Written::Node20 | Written::NodeNext,
            ))) => PackageLookup::Node,
            // With the modules of ECMAScript itself, a version either takes `Bundler` or finds
            // no package at all.
            Some(ModuleOption(Some(
                Written::Preserve
                | Written::Es6
                | Written::Es2015
                | Written::Es2020
                | Written::Es2022
                | Written::EsNext,
            ))) if !self.has_unread_base => PackageLookup::Bundler,
            _ => PackageLookup::Unstated,
        }
    }

    pub(super) fn packages(self) -> PackageOptions {
        let lookup = self.lookup();
        let base = self.base_url.as_deref();
        let directory = base.unwrap_or(&self.paths_directory);
        let joined = |target: &String| folder_path(directory, target);
        let mut mappings = self
            .paths
            .iter()
            .flatten()
            .map(|(key, targets)| (key.clone(), targets.iter().filter_map(joined).collect()))
            .collect::<Vec<(String, Vec<String>)>>();
        // TypeScript looks below `baseUrl` after `paths`, as if this key stood last.
        if let Some(every) = base.and_then(|base| folder_path(base, EVERY_SPECIFIER)) {
            mappings.push((EVERY_SPECIFIER.to_owned(), vec![every]));
        }
        PackageOptions {
            lookup,
            can_ask_for_node: self.can_ask_for_node,
            conditions: self.custom_conditions.unwrap_or_default(),
            mappings,
        }
    }
}

/// What one configuration states of packages.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct PackageOptions {
    pub(crate) lookup: PackageLookup,
    /// Whether a configuration that is not among the captured files can ask for the lookup of
    /// Node instead.
    pub(crate) can_ask_for_node: bool,
    /// The conditions of `exports` and `imports` it adds.
    pub(crate) conditions: Vec<String>,
    /// The keys of `paths` with the paths each names, in the project.
    mappings: Vec<(String, Vec<String>)>,
}

impl Default for PackageOptions {
    fn default() -> Self {
        CompilerOptions::default().packages()
    }
}

/// The paths TypeScript tries for a specifier before it looks for a package.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MappedPaths {
    pub(crate) paths: Vec<String>,
    /// Whether a key spells the specifier in full.
    pub(crate) is_exact: bool,
}

impl PackageOptions {
    /// The paths `specifier` has by the key that spells it, else by the pattern with the
    /// longest prefix, and those below `baseUrl`.
    pub(crate) fn mapped(&self, specifier: &str) -> MappedPaths {
        let mut mappings = self.mappings.iter();
        if let Some((_, paths)) = mappings.find(|(key, _)| key == specifier) {
            return MappedPaths {
                paths: paths.clone(),
                is_exact: true,
            };
        }
        let mut matches = self
            .mappings
            .iter()
            .filter_map(|(key, paths)| {
                let (prefix, suffix) = key.split_once('*')?;
                let matched = specifier.strip_prefix(prefix)?.strip_suffix(suffix)?;
                Some((prefix, matched, paths))
            })
            .collect::<Vec<_>>();
        // A stable order keeps `baseUrl` behind the keys that are written.
        matches.sort_by_key(|(prefix, ..)| std::cmp::Reverse(prefix.len()));
        let paths = matches
            .into_iter()
            .flat_map(|(_, matched, paths)| {
                paths.iter().filter_map(move |path| {
                    expanded_pattern(path, matched, EXPANDED_TARGET_BYTES_MAX)
                })
            })
            .collect();
        MappedPaths {
            paths,
            is_exact: false,
        }
    }

    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (conditions, tracker) = self.conditions.get_heap_size_with_tracker(tracker);
        let (mappings, tracker) = self.mappings.get_heap_size_with_tracker(tracker);
        (conditions.saturating_add(mappings), tracker)
    }
}

/// Who loads a module by a manifest. It decides which conditions of a target hold.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, Deserialize,
)]
pub(crate) enum ModuleReader {
    /// Node, for a JavaScript file.
    Node(Loader),
    /// TypeScript with [`PackageLookup::Node`].
    TypeScript(Loader),
    /// TypeScript with [`PackageLookup::Bundler`].
    Bundler(Loader),
    /// TypeScript with [`PackageLookup::Folders`].
    Folders,
    /// TypeScript with [`PackageLookup::Unstated`].
    Unstated(Loader),
}

impl ModuleReader {
    pub(crate) const fn language(self) -> ShippedLanguage {
        match self {
            Self::Node(_) => ShippedLanguage::JavaScript,
            Self::TypeScript(_) | Self::Bundler(_) | Self::Folders | Self::Unstated(_) => {
                ShippedLanguage::TypeScript
            }
        }
    }
}
