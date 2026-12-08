//! TypeScript file lookup modes from captured compiler and package settings.

use super::internal_modules::NestedManifest;
use super::{Loader, folder_path, manifest_directory};
use crate::PackageSource;
use rift_syntax::{EcmaScriptExtension, EcmaScriptWellKnownName};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ResolutionModes {
    configs: BTreeMap<String, Loader>,
    packages: BTreeMap<String, Loader>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CompilerOptions {
    module_resolution: Option<String>,
    module: Option<String>,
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
    ) -> Option<CompilerOptions> {
        if visiting.len() >= 64 || !visiting.insert(path.to_owned()) {
            return None;
        }
        let result = Self::read_options(path, sources, visiting);
        visiting.remove(path);
        result
    }

    fn read_options(
        path: &str,
        sources: &BTreeMap<&str, &str>,
        visiting: &mut BTreeSet<String>,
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
            if let Some(base) = config_path(directory, &base, sources)
                && let Some(inherited) = Self::read(&base, sources, visiting)
            {
                options.merge(inherited);
            }
        }
        options.merge(config.compiler_options);
        Some(options)
    }
}

impl CompilerOptions {
    fn merge(&mut self, other: Self) {
        if other.module_resolution.is_some() {
            self.module_resolution = other.module_resolution;
        }
        if other.module.is_some() {
            self.module = other.module;
        }
    }
}

fn config_path(directory: &str, base: &str, sources: &BTreeMap<&str, &str>) -> Option<String> {
    let file = |path: String| {
        if sources.contains_key(path.as_str()) {
            Some(path)
        } else {
            let path = format!("{path}{}", EcmaScriptExtension::Json.as_str());
            sources.contains_key(path.as_str()).then_some(path)
        }
    };
    if base.starts_with('.') {
        return file(folder_path(directory, base)?);
    }
    let mut directory = Some(directory);
    while let Some(folder) = directory {
        let package = folder_path(folder, &format!("node_modules/{base}"))?;
        if let Some(path) = file(package.clone()) {
            return Some(path);
        }
        let path = format!("{package}/tsconfig.json");
        if sources.contains_key(path.as_str()) {
            return Some(path);
        }
        directory = folder
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .or_else(|| (!folder.is_empty()).then_some(""));
    }
    None
}

impl ResolutionModes {
    pub(crate) fn captured<'a>(sources: impl Iterator<Item = PackageSource<'a>>) -> Self {
        let sources = sources.collect::<Vec<_>>();
        let configs = sources
            .iter()
            .map(|source| (source.path().as_str(), source.text()))
            .collect::<BTreeMap<_, _>>();
        let mut modes = Self::default();
        for source in sources {
            let path = source.path().as_str();
            if let Some(directory) = manifest_directory(path) {
                let module = serde_json::from_str::<NestedManifest>(source.text())
                    .ok()
                    .and_then(|manifest| manifest.module_type)
                    .and_then(|value| {
                        value
                            .as_str()
                            .map(|value| EcmaScriptWellKnownName::Module.matches(value))
                    })
                    .unwrap_or(false);
                modes.packages.insert(directory.to_owned(), loader(module));
            } else if let Some(directory) = path.strip_suffix("tsconfig.json")
                && (directory.is_empty() || directory.ends_with('/'))
            {
                let node = Config::read(path, &configs, &mut BTreeSet::new())
                    .and_then(|options| options.module_resolution.or(options.module))
                    .and_then(|value| EcmaScriptWellKnownName::parse(&value.to_ascii_lowercase()))
                    .is_some_and(|kind| {
                        matches!(
                            kind,
                            EcmaScriptWellKnownName::Node16 | EcmaScriptWellKnownName::NodeNext
                        )
                    });
                modes
                    .configs
                    .insert(directory.trim_end_matches('/').to_owned(), loader(node));
            }
        }
        modes
    }

    pub(crate) fn mode(&self, from: &str) -> Loader {
        if nearest(&self.configs, from) != Loader::Module {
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
        nearest(&self.packages, from)
    }

    pub(crate) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        [&self.configs, &self.packages].into_iter().fold(
            (0usize, tracker),
            |(total, tracker), map| {
                let (bytes, tracker) =
                    rift_protocol::retained_map_material(map, tracker, |_, tracker| (0, tracker));
                (total.saturating_add(bytes), tracker)
            },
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

fn nearest(modes: &BTreeMap<String, Loader>, path: &str) -> Loader {
    path.rmatch_indices('/')
        .find_map(|(end, _)| modes.get(&path[..end]))
        .or_else(|| modes.get(""))
        .copied()
        .unwrap_or(Loader::CommonJs)
}

#[cfg(test)]
mod tests {
    use super::{Loader, ResolutionModes};
    use crate::PackageSource;
    use rift_core::ProjectPath;

    #[test]
    fn inherited_1738_jsonc_options_keep_typescript_precedence() {
        let paths = ["package.json", "base.json", "other.json", "tsconfig.json"]
            .map(|path| ProjectPath::new(path).expect("path"));
        for (config, expected) in [
            (r#"{"extends":"./base"}"#, Loader::Module),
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
