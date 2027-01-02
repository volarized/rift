//! Reconsider a template when the file, a component naming it or a package
//! boundary between them changes. Everything else inherits its parent's rows.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{Excluded, Unbounded};

use rift_analysis::{FrameworkContext, PackageSource};
use rift_core::ProjectPath;
use rift_error::RiftError;

use super::{
    CommitBatch, CommitChanges, CommitFiles, CommitTemplates, CommitWindow, WorkspaceIndex,
    check_cancelled,
};

/// Resume the ordered source pass after the last file. The target pass
/// consumes its set and shares the manifest answers across turns.
#[derive(Default)]
pub(super) struct TemplatePass {
    after: Option<ProjectPath>,
    targets: BTreeSet<ProjectPath>,
    manifests: BTreeMap<ProjectPath, bool>,
    delta: CommitTemplates,
    owner: Owner,
}

#[derive(Default)]
enum Owner {
    #[default]
    First,
    Added(ProjectPath),
    Retained(ProjectPath),
}

impl CommitFiles {
    /// Remove links in the same batches that read their components. The
    /// private index then answers for all removed owners with one lookup.
    pub(super) fn clear_replaced(
        &mut self,
        commits: &CommitWindow<'_>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), RiftError> {
        if let Some(pass) = &mut self.templates
            && !pass.delta.removed.is_empty()
        {
            commits.clear_components(&pass.delta.removed, &super::BusyWait::new(cancelled))?;
            pass.delta.removed.clear();
        }
        Ok(())
    }
}

impl WorkspaceIndex {
    pub(super) fn commit_templates(
        &self,
        commits: &CommitWindow<'_>,
        parent: Option<i64>,
        files: &mut CommitFiles,
        batch: &mut CommitBatch,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<CommitTemplates>, RiftError> {
        let changes = &files.changes;
        let replaced = &files.replaced;
        let pass = files.templates.get_or_insert_default();
        let start = pass.after.take();
        let mut last = start.as_ref();
        let frameworks = self.framework_context();
        for (path, file) in
            changes.range::<ProjectPath, _>((last.map_or(Unbounded, Excluded), Unbounded))
        {
            if batch.full() {
                pass.after = last.cloned();
                return Ok(None);
            }
            last = Some(path);
            batch.count(file.as_ref().map_or(0, |(text, _, _)| text.len()));
            check_cancelled(cancelled)?;
            let previous = replaced.get(path);
            if let Some(parent) = parent {
                if previous.is_some_and(|old| FrameworkContext::component_source(path, &old.source))
                {
                    let named = commits.templates(parent, path)?;
                    if !named.is_empty() {
                        pass.delta.removed.insert(path.clone());
                        pass.targets.extend(named);
                    }
                }
                if previous.is_some() != file.is_some() && path.as_str().ends_with("/package.json")
                {
                    pass.targets.extend(commits.crossing(path)?);
                }
            }
            let Some((text, _, key)) = file else { continue };
            if FrameworkContext::template_path(path) {
                pass.targets.insert(path.clone());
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
                pass.targets.insert(target.clone());
                pass.delta
                    .components
                    .entry(target)
                    .or_default()
                    .insert(path.clone());
            }
        }

        if pass.delta.removed.is_empty()
            && pass.resolve(frameworks, commits, parent, changes, batch, cancelled)?
        {
            Ok(Some(std::mem::take(&mut pass.delta)))
        } else {
            pass.after = last.cloned();
            Ok(None)
        }
    }
}

impl TemplatePass {
    fn resolve(
        &mut self,
        frameworks: &FrameworkContext,
        commits: &CommitWindow<'_>,
        parent: Option<i64>,
        changes: &CommitChanges,
        batch: &mut CommitBatch,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool, RiftError> {
        let Self {
            targets,
            manifests,
            delta,
            owner,
            ..
        } = self;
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
        while !targets.is_empty() {
            if batch.full() {
                return Ok(false);
            }
            let target = targets.pop_first().expect("nonempty target set");
            batch.count(0);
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
            let added = delta.components.get(&target);
            let Some(owned) = owner.find(
                &target,
                added,
                parent.map(|_| commits),
                &mut present,
                batch,
                cancelled,
            )?
            else {
                targets.insert(target);
                return Ok(false);
            };
            *owner = Owner::First;
            let angular = frameworks.angular_template(&target, owned);
            if let Some(previous) = inherited {
                if angular != previous {
                    delta.inherited.insert(target, angular);
                }
            } else if angular {
                delta.angular.insert(target);
            }
        }
        Ok(true)
    }
}

impl Owner {
    fn find(
        &mut self,
        target: &ProjectPath,
        added: Option<&BTreeSet<ProjectPath>>,
        commits: Option<&CommitWindow<'_>>,
        present: &mut impl FnMut(ProjectPath) -> Result<bool, RiftError>,
        batch: &mut CommitBatch,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<bool>, RiftError> {
        let mut eligible = |component: &ProjectPath| {
            check_cancelled(cancelled)?;
            for manifest in FrameworkContext::separating_manifests(component, target) {
                if present(manifest)? {
                    return Ok::<_, RiftError>(false);
                }
            }
            Ok(true)
        };
        if let Some(added) = added
            && !matches!(self, Self::Retained(_))
        {
            let start = match &*self {
                Self::Added(path) => Excluded(path),
                _ => Unbounded,
            };
            for component in added.range::<ProjectPath, _>((start, Unbounded)) {
                if eligible(component)? {
                    return Ok(Some(true));
                }
                batch.count(0);
                if batch.full() {
                    *self = Self::Added(component.clone());
                    return Ok(None);
                }
            }
        }
        let Some(commits) = commits else {
            return Ok(Some(false));
        };
        let after = match &*self {
            Self::Retained(path) => path.as_str(),
            _ => "",
        };
        if batch.full() {
            return Ok(None);
        }
        let room = super::SEED_BATCH_FILES - batch.visits;
        let owners = commits.owners(target, after, room)?;
        let more = owners.len() == room;
        for component in owners {
            batch.count(0);
            if eligible(&component)? {
                return Ok(Some(true));
            }
            *self = Self::Retained(component);
        }
        Ok((!more).then_some(false))
    }
}
