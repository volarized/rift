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

/// The folder npm installs dependencies into.
const NODE_MODULES: &str = "node_modules";

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ResolutionModes {
    configs: BTreeMap<String, PackageOptions>,
    packages: BTreeMap<String, Loader>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Config {
    #[serde(default)]
    compiler_options: CompilerOptions,
    extends: Option<Extends>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Extends {
    Path(String),
    Paths(Vec<String>),
}

impl Config {
    /// Read captured JSONC and merge inherited compiler options in extends order.
    fn read(
        path: &str,
        sources: &BTreeMap<&str, &str>,
        visiting: &mut BTreeSet<String>,
        memo: &mut BTreeMap<String, Option<CompilerOptions>>,
    ) -> Option<CompilerOptions> {
        if visiting.len() >= 64 || !visiting.insert(path.to_owned()) {
            return None;
        }
        let result = if let Some(options) = memo.get(path) {
            options.clone()
        } else {
            let options = Self::read_options(path, sources, visiting, memo);
            memo.insert(path.to_owned(), options.clone());
            options
        };
        visiting.remove(path);
        result
    }

    fn read_options(
        path: &str,
        sources: &BTreeMap<&str, &str>,
        visiting: &mut BTreeSet<String>,
        memo: &mut BTreeMap<String, Option<CompilerOptions>>,
    ) -> Option<CompilerOptions> {
        // Read a value first so trailing commas in unselected fields are accepted too.
        let value: serde_json_lenient::Value =
            serde_json_lenient::from_str(sources.get(path)?).ok()?;
        let config: Self = serde_json_lenient::from_value(value).ok()?;
        let mut options = CompilerOptions::default();
        let inherited = match config.extends {
            Some(Extends::Path(path)) => vec![path],
            Some(Extends::Paths(paths)) => paths,
            None => Vec::new(),
        };
        let directory = path.rsplit_once('/').map_or("", |(directory, _)| directory);
        for base in inherited {
            let inherited = config_path(directory, &base, sources)
                .and_then(|base| Self::read(&base, sources, visiting, memo));
            if let Some(inherited) = inherited {
                options.merge(inherited);
            } else {
                options.has_unread_base = true;
                options.can_ask_for_node = true;
            }
        }
        options.merge(config.compiler_options.written_in(directory));
        Some(options)
    }
}

#[derive(Deserialize)]
struct ConfigPackage {
    tsconfig: Option<serde_json::Value>,
    exports: Option<Exports>,
}

fn config_file(sources: &BTreeMap<&str, &str>, path: String) -> Option<String> {
    if sources.contains_key(path.as_str()) {
        Some(path)
    } else if !path.ends_with(EcmaScriptExtension::Json.as_str()) {
        let path = format!("{path}{}", EcmaScriptExtension::Json.as_str());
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

fn config_path(directory: &str, base: &str, sources: &BTreeMap<&str, &str>) -> Option<String> {
    if base.starts_with("./") || base.starts_with("../") {
        return config_file(sources, folder_path(directory, base)?);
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
        let manifest = sources
            .get(format!("{package}/{PACKAGE_MANIFEST}").as_str())
            .and_then(|text| serde_json::from_str::<ConfigPackage>(text).ok());
        if let Some(exports) = manifest
            .as_ref()
            .and_then(|manifest| manifest.exports.as_ref())
        {
            let subpath = if rest.is_empty() {
                ".".to_owned()
            } else {
                format!("./{rest}")
            };
            let exported = match exports {
                Exports::Direct(path) if rest.is_empty() => Some((path.as_str(), None)),
                Exports::Subpaths(_) => {
                    exports
                        .subpath_claim(&subpath)
                        .and_then(|(target, capture)| {
                            target
                                .selected_target(
                                    false,
                                    consumer_conditions(
                                        rift_syntax::ShippedLanguage::TypeScript,
                                        Loader::CommonJs,
                                    ),
                                )
                                .map(|path| (path, capture))
                        })
                }
                Exports::Direct(_) => None,
            };
            if let Some((target, capture)) = exported
                && let Some(target) = expanded_target(target, capture)
                && target
                    .strip_prefix("./")
                    .is_some_and(export_subpath_is_valid)
                && target.ends_with(EcmaScriptExtension::Json.as_str())
            {
                let path = folder_path(&package, &target)?;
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
            if let Some(path) = config_file(sources, candidate.clone()) {
                return Some(path);
            }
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
                && let Some(path) = config_file(sources, folder_path(&candidate, config)?)
            {
                return Some(path);
            }
            if let Some(path) = config_file(sources, format!("{candidate}/tsconfig")) {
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
    pub(crate) fn captured<'a>(sources: impl Iterator<Item = PackageSource<'a>>) -> Self {
        let sources = configuration_sources(sources);
        let configs = sources
            .iter()
            .map(|source| (source.path().as_str(), source.text()))
            .collect::<BTreeMap<_, _>>();
        let mut modes = Self::default();
        for source in sources {
            let path = source.path().as_str();
            if let Some(directory) = manifest_directory(path) {
                let module = serde_json::from_str::<NestedManifest>(source.text())
                    .is_ok_and(|manifest| manifest.module_type == Some(ModuleType::Module));
                modes.packages.insert(directory.to_owned(), loader(module));
            } else if let Some(directory) = path.strip_suffix("tsconfig.json")
                && (directory.is_empty() || directory.ends_with('/'))
                // A dependency's own tsconfig.json does not scope its files: the program's
                // options apply to every file it loads, as TypeScript's program.ts does.
                && !path
                    .split('/')
                    .any(|segment| segment == NODE_MODULES)
            {
                let options =
                    Config::read(path, &configs, &mut BTreeSet::new(), &mut BTreeMap::new())
                        .map(CompilerOptions::packages)
                        .unwrap_or_default();
                modes
                    .configs
                    .insert(directory.trim_end_matches('/').to_owned(), options);
            }
        }
        modes
    }

    /// Node module modes preserve import calls even in a `CommonJS` source file.
    pub(crate) fn dynamic_import_mode(&self, from: &str) -> Loader {
        loader(self.package_lookup(from) == PackageLookup::Node)
    }

    /// The options of the nearest configuration above the file `from`.
    pub(crate) fn package_options(&self, from: &str) -> Option<&PackageOptions> {
        nearest(&self.configs, from)
    }

    pub(crate) fn package_lookup(&self, from: &str) -> PackageLookup {
        self.package_options(from)
            .map_or(PackageLookup::Unstated, |options| options.lookup)
    }

    /// The loader of an import call and that of a static import in the files of `directory`.
    /// The extension of a file can decide the second in place of the manifest, but only where
    /// the options select Node module modes.
    pub(crate) fn loaders(&self, directory: &str) -> (Loader, Loader) {
        let within = format!("{directory}/");
        match self.dynamic_import_mode(&within) {
            Loader::Module => (Loader::Module, self.package_loader(&within)),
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
        let (configs, tracker) = rift_protocol::retained_map_material(
            &self.configs,
            tracker,
            PackageOptions::retained_size,
        );
        let (packages, tracker) =
            rift_protocol::retained_map_material(&self.packages, tracker, |_, tracker| {
                (0, tracker)
            });
        (configs.saturating_add(packages), tracker)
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
        // The longest key stands first and the others behind it, as tried paths.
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
}
