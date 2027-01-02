//! Reconsider a template when the file, a component naming it or a package
//! boundary between them changes. Everything else inherits its parent's rows.

use std::collections::{BTreeMap, BTreeSet};

use rift_analysis::{FrameworkContext, PackageSource};
use rift_core::ProjectPath;
use rift_error::RiftError;

use super::{
    CommitChanges, CommitTemplates, CommitWindow, StoredFile, WorkspaceIndex, check_cancelled,
};

impl WorkspaceIndex {
    pub(super) fn commit_templates(
        &self,
        commits: &CommitWindow<'_>,
        parent: Option<i64>,
        replaced: &BTreeMap<ProjectPath, StoredFile>,
        changes: &CommitChanges,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<CommitTemplates, RiftError> {
        let mut delta = CommitTemplates::default();
        let mut targets = BTreeSet::new();
        let frameworks = self.framework_context();
        for (path, file) in changes {
            check_cancelled(cancelled)?;
            let previous = replaced.get(path);
            if let Some(parent) = parent {
                if previous.is_some_and(|old| FrameworkContext::component_source(path, &old.source))
                {
                    let named = commits.templates(parent, path)?;
                    if !named.is_empty() {
                        delta.removed.insert(path.clone());
                        targets.extend(named);
                    }
                }
                if previous.is_some() != file.is_some() && path.as_str().ends_with("/package.json")
                {
                    targets.extend(commits.crossing(path)?);
                }
            }
            let Some((text, _, key)) = file else { continue };
            if FrameworkContext::template_path(path) {
                targets.insert(path.clone());
            }
            if !FrameworkContext::component_source(path, text) {
                continue;
            }
            // Only what the component states is independent of the tree. Never
            // borrow the checkout's choice of package or template ownership.
            let parsed;
            let source = if self
                .text_file(path)
                .is_some_and(|file| file.file_key() == key || file.content() == text)
            {
                frameworks
            } else {
                parsed = frameworks.resolve_file(
                    PackageSource::new(path, text).with_identity(key),
                    false,
                    None,
                    cancelled,
                )?;
                &parsed
            };
            for target in source.templates_of(path) {
                delta
                    .components
                    .entry(target)
                    .or_default()
                    .insert(path.clone());
            }
        }
        targets.extend(delta.components.keys().cloned());
        let mut manifests = BTreeMap::new();
        let mut present = |manifest: ProjectPath| -> Result<bool, RiftError> {
            if let Some(file) = changes.get(&manifest) {
                return Ok(file.is_some());
            }
            let Some(parent) = parent else {
                return Ok(false);
            };
            if let Some(&known) = manifests.get(&manifest) {
                return Ok(known);
            }
            let found = commits.reading(parent, &manifest)?.is_some();
            manifests.insert(manifest, found);
            Ok(found)
        };
        for target in targets {
            check_cancelled(cancelled)?;
            let inherited = match changes.get(&target) {
                Some(None) => continue,
                Some(Some(_)) => None,
                None => {
                    let Some(parent) = parent else { continue };
                    let Some(angular) = commits.reading(parent, &target)? else {
                        continue;
                    };
                    Some(angular)
                }
            };
            let added = delta.components.get(&target).into_iter().flatten();
            let owned = has_owner(&target, added, &mut present)?
                || (parent.is_some() && retained_owner(commits, &target, changes, &mut present)?);
            let angular = frameworks.angular_template(&target, owned);
            if let Some(previous) = inherited {
                if angular != previous {
                    delta.inherited.insert(target, angular);
                }
            } else if angular {
                delta.angular.insert(target);
            }
        }
        Ok(delta)
    }
}

fn has_owner<'a>(
    target: &ProjectPath,
    components: impl Iterator<Item = &'a ProjectPath>,
    present: &mut impl FnMut(ProjectPath) -> Result<bool, RiftError>,
) -> Result<bool, RiftError> {
    'component: for component in components {
        for manifest in FrameworkContext::separating_manifests(component, target) {
            if present(manifest)? {
                continue 'component;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

fn retained_owner(
    commits: &CommitWindow<'_>,
    target: &ProjectPath,
    changes: &CommitChanges,
    present: &mut impl FnMut(ProjectPath) -> Result<bool, RiftError>,
) -> Result<bool, RiftError> {
    let mut after = None;
    while let Some(owner) =
        commits.next_owner(target, after.as_ref().map_or("", ProjectPath::as_str))?
    {
        if !changes.contains_key(&owner) && has_owner(target, std::iter::once(&owner), present)? {
            return Ok(true);
        }
        after = Some(owner);
    }
    Ok(false)
}
