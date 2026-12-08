//! TypeScript file lookup modes from captured compiler and package settings.

use super::{Loader, Manifest, manifest_directory};
use crate::PackageSource;
use rift_syntax::{EcmaScriptExtension, EcmaScriptWellKnownName};
use serde::Deserialize;
use std::collections::BTreeMap;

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
}

impl ResolutionModes {
    pub(crate) fn captured<'a>(sources: impl Iterator<Item = PackageSource<'a>>) -> Self {
        let mut modes = Self::default();
        for source in sources {
            let path = source.path().as_str();
            if let Some(directory) = manifest_directory(path) {
                let module = serde_json::from_str::<Manifest>(source.text())
                    .ok()
                    .and_then(|manifest| {
                        manifest
                            .get("type")?
                            .as_str()
                            .map(|value| EcmaScriptWellKnownName::Module.matches(value))
                    })
                    .unwrap_or(false);
                modes.packages.insert(directory.to_owned(), loader(module));
            } else if let Some(directory) = path.strip_suffix("tsconfig.json")
                && (directory.is_empty() || directory.ends_with('/'))
            {
                let node = serde_json::from_str::<Config>(source.text())
                    .ok()
                    .and_then(|config| {
                        config
                            .compiler_options
                            .module_resolution
                            .or(config.compiler_options.module)
                    })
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
