//! Cargo path dependencies whose library roots belong to the selected project.

use std::collections::BTreeMap;

use rift_core::ProjectPath;
use rift_syntax::{RustAttribute, StaticCall};

use super::{ArgumentSite, File, Namespaces, Target, Work};
use crate::ModulePlacementInput;
use crate::analyzer::module::cargo_library_target;

#[derive(Default)]
pub(super) struct LocalCrates {
    // A repeated extern name has no unique target.
    dependencies: BTreeMap<String, BTreeMap<String, Option<String>>>,
}

impl LocalCrates {
    pub(super) fn from_manifests(
        input: &ModulePlacementInput<'_>,
        roots: &BTreeMap<String, Option<&str>>,
        files: &BTreeMap<&str, File<'_>>,
        work: &mut Work,
    ) -> Option<Self> {
        let mut result = Self::default();
        if !input.namespace().is_local() || roots.len() < 2 {
            return Some(result);
        }
        let mut manifests = BTreeMap::new();
        let mut libraries = BTreeMap::new();
        for source in input.files().iter().chain(input.context_sources()) {
            if !work.charge() {
                return None;
            }
            let path = source.path().as_str();
            let directory = if path == "Cargo.toml" {
                ""
            } else if let Some(directory) = path.strip_suffix("/Cargo.toml") {
                directory
            } else {
                continue;
            };
            if source.text().len() > input.syntax().source_bytes_max() {
                continue;
            }
            let Ok(manifest) = toml::from_str::<toml::Table>(source.text()) else {
                continue;
            };
            manifests.insert(directory, manifest);
            if let Some((package, library, Some(root))) =
                cargo_library_target(directory, source.text())
                && roots.get(&library).copied().flatten() == Some(root.as_str())
            {
                libraries.insert(directory, (package, library, root));
            }
        }
        for (&directory, (_, library, root)) in &libraries {
            if !work.charge() {
                return None;
            }
            let manifest = manifests.get(directory)?;
            let workspace = workspace(directory, manifest, &manifests, work);
            let edition = manifest.get("package")?.get("edition").and_then(|edition| {
                if edition.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                    workspace?.1.get("package")?.get("edition")?.as_str()
                } else {
                    edition.as_str()
                }
            });
            if !matches!(edition, Some("2018" | "2021" | "2024"))
                || files.get(root.as_str()).is_some_and(|file| {
                    file.document
                        .source
                        .contains(RustAttribute::NoImplicitPrelude.as_str())
                })
            {
                continue;
            }
            let Some(dependencies) = manifest.get("dependencies").and_then(toml::Value::as_table)
            else {
                continue;
            };
            for (name, dependency) in dependencies {
                if !work.charge() {
                    return None;
                }
                if let Some((alias, target)) =
                    local_dependency(name, dependency, directory, workspace, &libraries, work)
                    && target != library
                {
                    result
                        .dependencies
                        .entry(library.clone())
                        .or_default()
                        .entry(alias)
                        .and_modify(|target| *target = None)
                        .or_insert(Some(target.clone()));
                }
            }
        }
        (!work.exhausted).then_some(result)
    }
}

impl<'source> Namespaces<'source> {
    pub(super) fn local_crate_call(
        &self,
        file: &File<'source>,
        call: &StaticCall,
        work: &mut Work,
    ) -> Option<Target<'source>> {
        if self.local_crates.dependencies.is_empty() {
            return None;
        }
        let position = call.range.start;
        let module = self.module(file, position, work)?;
        let dependencies = self.local_crates.dependencies.get(module.first()?)?;
        if file.blocked(position, work) {
            return None;
        }
        let text = file.text(call.callee_range)?;
        let parts = super::path_segments(text.strip_prefix("::").unwrap_or(text), work);
        let site = parts.as_deref().map_or(ArgumentSite::Unknown, |parts| {
            super::owner_site(file, call.callee_range, parts)
        });
        let mut path = self.spelled_parts(file, position, parts.as_deref()?, true, work)?;
        let (head, tail) = path.split_first_mut()?;
        if tail.is_empty() {
            return None;
        }
        let target = dependencies.get(head)?.as_ref()?;
        if file
            .document
            .source
            .contains(RustAttribute::NoImplicitPrelude.as_str())
        {
            return None;
        }
        head.clone_from(target);
        self.extern_local_callee(file, call, &path, site, work)
    }
}

fn local_dependency<'a>(
    name: &str,
    dependency: &toml::Value,
    directory: &str,
    workspace: Option<(&str, &toml::Value)>,
    libraries: &'a BTreeMap<&str, (String, String, String)>,
    work: &mut Work,
) -> Option<(String, &'a String)> {
    let (directory, selector) =
        if dependency.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
            let (directory, workspace) = workspace?;
            (directory, workspace.get("dependencies")?.get(name)?)
        } else {
            (directory, dependency)
        };
    if [selector, dependency].into_iter().any(|entry| {
        entry.get("optional").and_then(toml::Value::as_bool) == Some(true)
            || entry.get("git").is_some()
            || entry.get("registry").is_some()
    }) {
        return None;
    }
    let path = checked_directory(directory, selector.get("path")?.as_str()?, work)?;
    let (package, library, _) = libraries.get(path.as_str())?;
    let selected = selector
        .get("package")
        .map_or(Some(name), toml::Value::as_str)?;
    if selected != package {
        return None;
    }
    let alias = if name == package {
        library.clone()
    } else {
        name.replace('-', "_")
    };
    Some((alias, library))
}

fn workspace<'a>(
    directory: &'a str,
    manifest: &toml::Table,
    manifests: &'a BTreeMap<&str, toml::Table>,
    work: &mut Work,
) -> Option<(&'a str, &'a toml::Value)> {
    if let Some(relative) = manifest.get("package")?.get("workspace") {
        let path = checked_directory(directory, relative.as_str()?, work)?;
        let (&directory, manifest) = manifests.get_key_value(path.as_str())?;
        return Some((directory, manifest.get("workspace")?));
    }
    let mut ancestor = directory;
    loop {
        if !work.charge() {
            return None;
        }
        if let Some(workspace) = manifests
            .get(ancestor)
            .and_then(|manifest| manifest.get("workspace"))
        {
            return Some((ancestor, workspace));
        }
        if ancestor.is_empty() {
            return None;
        }
        ancestor = ancestor.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
}

fn checked_directory(parent: &str, relative: &str, work: &mut Work) -> Option<ProjectPath> {
    if relative.is_empty() || relative.starts_with('/') || relative.contains('\\') {
        return None;
    }
    let mut segments = parent
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    for part in relative.split('/') {
        if !work.charge() {
            return None;
        }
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
