//! The compiler options that decide which file a package specifier names.

use std::fmt;

use rift_syntax::{EcmaScriptModuleOption, ShippedLanguage};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use super::{EXPANDED_TARGET_BYTES_MAX, Loader, expanded_pattern, folder_path};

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
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, serde::Serialize)]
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
    #[serde(skip)]
    base_url_outside: bool,
    #[serde(deserialize_with = "readable")]
    pub(super) out_dir: Option<String>,
    #[serde(deserialize_with = "readable")]
    allow_js: Option<bool>,
    #[serde(deserialize_with = "read_paths")]
    paths: Option<PathMappings>,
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

/// JSON property order breaks ties between patterns with equal prefixes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct PathMappings(Vec<(String, Vec<String>)>);

struct PathsVisitor;
impl<'de> serde::de::Visitor<'de> for PathsVisitor {
    type Value = Option<PathMappings>;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("TypeScript path mappings")
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut paths: Vec<(String, Vec<String>)> = Vec::new();
        let mut readable = true;
        while let Some((name, value)) = map.next_entry::<String, serde_json::Value>()? {
            match serde_json::from_value::<Vec<String>>(value) {
                Ok(targets) => {
                    if let Some((_, held)) = paths.iter_mut().find(|(key, _)| key == &name) {
                        *held = targets;
                    } else {
                        paths.push((name, targets));
                    }
                }
                Err(_) => readable = false,
            }
        }
        Ok(readable.then_some(PathMappings(paths)))
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {}
        Ok(None)
    }
    fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
        Ok(None)
    }
    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Self::Value, E> {
        Ok(None)
    }
}
fn read_paths<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<PathMappings>, D::Error> {
    deserializer.deserialize_any(PathsVisitor)
}

/// A value of `module` or `moduleResolution`, or none for a value no option has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(from = "String")]
pub(super) struct ModuleOption(pub(super) Option<EcmaScriptModuleOption>);

impl serde::Serialize for ModuleOption {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde::Serialize::serialize(&self.0.map(EcmaScriptModuleOption::as_str), serializer)
    }
}

impl From<String> for ModuleOption {
    fn from(value: String) -> Self {
        Self(EcmaScriptModuleOption::parse(&value.to_ascii_lowercase()))
    }
}

/// An option with a value of another type counts as not written, and the others stay.
pub(super) fn readable<'de, T: DeserializeOwned, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

impl CompilerOptions {
    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (conditions, tracker) = self.custom_conditions.get_heap_size_with_tracker(tracker);
        let (base, tracker) = self.base_url.get_heap_size_with_tracker(tracker);
        let (out, tracker) = self.out_dir.get_heap_size_with_tracker(tracker);
        let (directory, tracker) = self.paths_directory.get_heap_size_with_tracker(tracker);
        let (paths, tracker) = match &self.paths {
            Some(paths) => paths.0.get_heap_size_with_tracker(tracker),
            None => (0, tracker),
        };
        (
            conditions
                .saturating_add(base)
                .saturating_add(out)
                .saturating_add(directory)
                .saturating_add(paths),
            tracker,
        )
    }

    /// The same options with the paths they write joined to `directory`, the folder of their
    /// configuration.
    pub(super) fn written_in(mut self, directory: &str) -> Self {
        if let Some(base) = self.base_url.take() {
            self.base_url = folder_path(directory, &base);
            self.base_url_outside = self.base_url.is_none();
        }
        self.out_dir = self.out_dir.and_then(|out| folder_path(directory, &out));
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
        if other.base_url.is_some() || other.base_url_outside {
            self.base_url = other.base_url;
            self.base_url_outside = other.base_url_outside;
        }
        self.out_dir = other.out_dir.or(self.out_dir.take());
        self.allow_js = other.allow_js.or(self.allow_js);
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

    pub(super) fn javascript_default(&mut self) {
        self.allow_js.get_or_insert(true);
    }

    pub(super) fn packages(self) -> PackageOptions {
        let lookup = self.lookup();
        let base = self.base_url.as_deref();
        let directory = base.unwrap_or(&self.paths_directory);
        let joined = |target: &String| {
            let written_extension = target
                .rsplit('/')
                .next()
                .is_some_and(|name| name.contains('.'));
            (!self.base_url_outside)
                .then(|| folder_path(directory, target))
                .flatten()
                .map(|path| (path, written_extension))
        };
        let mappings = self
            .paths
            .iter()
            .flat_map(|paths| &paths.0)
            .map(|(key, targets)| (key.clone(), targets.iter().map_while(joined).collect()))
            .collect::<Vec<(String, Vec<(String, bool)>)>>();

        PackageOptions {
            lookup,
            can_ask_for_node: self.can_ask_for_node,
            conditions: self.custom_conditions.unwrap_or_default(),
            mappings,
            base_url: self.base_url,
            selectable: !self.has_unread_base || self.paths.is_some(),
            javascript: self.allow_js.unwrap_or(false),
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
    mappings: Vec<(String, Vec<(String, bool)>)>,
    base_url: Option<String>,
    pub(crate) selectable: bool,
    pub(crate) javascript: bool,
}

impl Default for PackageOptions {
    fn default() -> Self {
        CompilerOptions::default().packages()
    }
}

/// The paths TypeScript tries for a specifier before it looks for a package.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct MappedPaths {
    pub(crate) paths: Vec<String>,
    /// Whether each target's paths entry writes an extension before substitution.
    pub(crate) written_extensions: Vec<bool>,
    /// Whether a key spells the specifier in full.
    pub(crate) is_exact: bool,
    pub(crate) selectable: bool,
    pub(crate) javascript: bool,
}

impl PackageOptions {
    pub(super) fn same_paths(&self, other: &Self) -> bool {
        self.base_url == other.base_url && self.mappings == other.mappings
    }

    /// The paths `specifier` has by the key that spells it, else by the pattern with the
    /// longest prefix. Only an unmatched key permits lookup below `baseUrl`.
    pub(crate) fn mapped(&self, specifier: &str) -> MappedPaths {
        let exact = self.mappings.iter().find(|(key, _)| key == specifier);
        let mut matched_key = exact.is_some();
        let mut paths = if let Some((_, paths)) = exact {
            paths.clone()
        } else {
            let mut selected = None;
            for (key, paths) in &self.mappings {
                let Some((prefix, suffix)) = key.split_once('*') else {
                    continue;
                };
                if suffix.contains('*') {
                    continue;
                }
                let Some(matched) = specifier
                    .strip_prefix(prefix)
                    .and_then(|rest| rest.strip_suffix(suffix))
                else {
                    continue;
                };
                if selected
                    .as_ref()
                    .is_none_or(|(length, _, _)| prefix.len() > *length)
                {
                    selected = Some((prefix.len(), matched, paths));
                }
            }
            matched_key = selected.is_some();
            selected
                .map(|(_, matched, paths)| {
                    paths
                        .iter()
                        .filter_map(|(path, extension)| {
                            expanded_pattern(path, matched, EXPANDED_TARGET_BYTES_MAX)
                                .map(|path| (path, *extension))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        if !matched_key
            && let Some(path) = self
                .base_url
                .as_deref()
                .and_then(|base| folder_path(base, specifier))
        {
            paths.push((path, false));
        }
        let written_extensions = paths.iter().map(|(_, extension)| *extension).collect();
        let paths = paths.into_iter().map(|(path, _)| path).collect();
        MappedPaths {
            paths,
            written_extensions,
            is_exact: exact.is_some(),
            selectable: self.selectable,
            javascript: self.javascript,
        }
    }

    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        let (conditions, tracker) = self.conditions.get_heap_size_with_tracker(tracker);
        let (mappings, tracker) = self.mappings.get_heap_size_with_tracker(tracker);
        let (base, tracker) = self.base_url.get_heap_size_with_tracker(tracker);
        (
            conditions.saturating_add(mappings).saturating_add(base),
            tracker,
        )
    }
}

/// The syntax at a module specifier decides its loader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub(crate) enum ImportKind {
    Static,
    Require,
    Dynamic,
    Type,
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
