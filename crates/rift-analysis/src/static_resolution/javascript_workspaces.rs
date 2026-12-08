//! Captured ECMAScript workspace dependencies with explicit package entries.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rift_core::ProjectPath;

use super::Work;
use crate::ModulePlacementInput;
use crate::analyzer::module::typescript::{PACKAGE_MANIFEST, direct_root_export, folder_path};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct WorkspacePackages {
    entries: BTreeMap<String, Option<ProjectPath>>,
    dependencies: BTreeMap<String, BTreeSet<String>>,
}

impl WorkspacePackages {
    pub(super) fn witness(&self) -> impl serde::Serialize + '_ {
        let entries = self
            .entries
            .iter()
            .map(|(name, entry)| (name, entry.as_ref().map(ProjectPath::as_str)))
            .collect::<Vec<_>>();
        (entries, &self.dependencies)
    }

    pub(super) fn retained_size<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        use get_size2::GetSize as _;
        use rift_protocol::{btree_material_bytes, retained_map_material};
        let (entries, tracker) = retained_map_material(&self.entries, tracker, |entry, tracker| {
            entry.get_heap_size_with_tracker(tracker)
        });
        let (dependencies, tracker) =
            retained_map_material(&self.dependencies, tracker, |items, tracker| {
                let (heap, tracker) = items.get_heap_size_with_tracker(tracker);
                (
                    heap.saturating_add(btree_material_bytes::<String, ()>(items.len())),
                    tracker,
                )
            });
        (entries.saturating_add(dependencies), tracker)
    }

    pub(super) fn matcher(input: &ModulePlacementInput<'_>) -> Option<ignore::overrides::Override> {
        if !input.namespace().is_local() {
            return None;
        }
        let manifest = input
            .files()
            .iter()
            .chain(input.context_sources())
            .find(|source| source.path().as_str() == PACKAGE_MANIFEST)?;
        (manifest.text().len() <= input.syntax().source_bytes_max()).then_some(())?;
        rift_dependency::node_workspace_globs(Path::new(""), manifest.text().as_bytes())
    }

    pub(super) fn record(
        &mut self,
        directory: &str,
        source: &str,
        manifest: &crate::analyzer::module::typescript::Manifest,
        work: &mut Work,
    ) -> Option<()> {
        if let Some(name) = manifest.get("name").and_then(serde_json::Value::as_str) {
            let target = direct_root_export(source)
                .and_then(|path| folder_path(directory, path.as_str()))
                .and_then(|path| ProjectPath::new(path).ok());
            self.entries
                .entry(name.to_owned())
                .and_modify(|target| *target = None)
                .or_insert(target);
        }
        let mut declared = BTreeMap::<&str, bool>::new();
        for section in ["dependencies", "devDependencies", "optionalDependencies"] {
            let Some(dependencies) = manifest.get(section).and_then(serde_json::Value::as_object)
            else {
                continue;
            };
            for (name, selector) in dependencies {
                if !work.charge() {
                    return None;
                }
                let workspace = matches!(
                    selector.as_str(),
                    Some("workspace:*" | "workspace:^" | "workspace:~")
                );
                declared
                    .entry(name)
                    .and_modify(|previous| *previous &= workspace)
                    .or_insert(workspace);
            }
        }
        self.dependencies.insert(
            directory.to_owned(),
            declared
                .into_iter()
                .filter(|(_, workspace)| *workspace)
                .map(|(name, _)| name.to_owned())
                .collect(),
        );
        Some(())
    }

    pub(super) fn entry(&self, package: &str) -> Option<&ProjectPath> {
        self.entries.get(package)?.as_ref()
    }

    pub(super) fn depends_on(&self, directory: &str, package: &str) -> bool {
        self.dependencies
            .get(directory)
            .is_some_and(|dependencies| dependencies.contains(package))
    }
}
