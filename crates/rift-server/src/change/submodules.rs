//! The submodules that differ between two states, one record each.

use std::collections::BTreeSet;
use std::sync::Arc;

use rift_error::RiftError;
use rift_history::RecordedSubmodules;
use rift_index::{WorkspaceIndexLimits, WorkspaceSourcePolicy};
use rift_protocol::change::{ChangeKind, ContributionChange, SubmoduleChange};

use super::{ComparedReads, SelectedSide, go_on};
use crate::read::ReadService;

/// Whether `path` is a file inside one of `submodules`.
pub(super) fn is_below(path: &str, submodules: &RecordedSubmodules) -> bool {
    !submodules.is_empty()
        && path
            .match_indices('/')
            .any(|(end, _)| submodules.contains_key(&path[..end]))
}

/// One record for each submodule whose commit differs between the two `states`, ordered by
/// path. A submodule that the rules of either state hide has none, and is named nowhere.
///
/// # Errors
/// Refuses rules that cannot be read, and returns an error once `cancelled` answers true.
pub(super) fn compare(
    states: &[SelectedSide; 2],
    reads: ComparedReads<'_>,
    limits: WorkspaceIndexLimits,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<ContributionChange>, RiftError> {
    let [before, after] = states;
    let paths = before
        .submodules
        .keys()
        .chain(after.submodules.keys())
        .collect::<BTreeSet<_>>();
    let mut changes = Vec::new();
    let mut built = None;
    for path in paths {
        go_on(cancelled)?;
        let change = SubmoduleChange {
            path: path.clone(),
            before: before.submodules.get(path).cloned(),
            after: after.submodules.get(path).cloned(),
        };
        if change.before == change.after {
            continue;
        }
        // Rules that are not at hand take a walk of the checkout.
        let rules: &Rules = match &mut built {
            Some(rules) => rules,
            unbuilt => unbuilt.insert(both_rules(states, reads, limits, cancelled)?),
        };
        if !is_shown(states, path, rules, cancelled)? {
            continue;
        }
        changes.push(ContributionChange {
            kind: match (&change.before, &change.after) {
                (None, _) => ChangeKind::Added,
                (_, None) => ChangeKind::Removed,
                _ => ChangeKind::Modified,
            },
            before: None,
            after: None,
            submodule: Some(change),
        });
    }
    Ok(changes)
}

type Rules = [Arc<WorkspaceSourcePolicy>; 2];

/// The rules of the two `states`, those of one checkout only once.
fn both_rules(
    states: &[SelectedSide; 2],
    reads: ComparedReads<'_>,
    limits: WorkspaceIndexLimits,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Rules, RiftError> {
    let [before, after] = states;
    let rules = |state| rules(state, reads, limits, cancelled);
    if before.root != after.root || before.selector.profile != after.selector.profile {
        return Ok([rules(before)?, rules(after)?]);
    }
    let shared = rules(if before.policy.is_some() {
        before
    } else {
        after
    })?;
    Ok([Arc::clone(&shared), shared])
}

/// Whether the `rules` of both `states` show a file of the submodule at `path`: one that the
/// index of its checkout names, or where nothing is checked out, one directly in its folder.
fn is_shown(
    states: &[SelectedSide; 2],
    path: &str,
    rules: &Rules,
    cancelled: &dyn Fn() -> bool,
) -> Result<bool, RiftError> {
    let checkouts = if Arc::ptr_eq(&rules[0], &rules[1]) {
        1
    } else {
        2
    };
    for (state, rules) in states.iter().zip(rules).take(checkouts) {
        let folder = state.root.join(path);
        if !rules.may_include_descendant(&folder) {
            return Ok(false);
        }
        let is_visible = |file: &str| rules.visible(&folder.join(file));
        let child = rift_history::saved_submodule(&state.root, path);
        let staged = child.ok().flatten().and_then(|child| {
            // A question that nobody waits for ends at the next file.
            child.stages_file(&|file| cancelled() || is_visible(file))
        });
        go_on(cancelled)?;
        if !staged.unwrap_or_else(|| possible_names(state).any(|name| is_visible(&name))) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A file name for each pattern of the workspace that selects files, and one more, to ask the
/// rules about a folder whose files are unknown. A pattern that no such name matches, as one
/// with a set of characters, shows nothing.
fn possible_names(state: &SelectedSide) -> impl Iterator<Item = String> {
    let visibility = &state.visibility;
    let patterns = visibility
        .include()
        .iter()
        .chain(visibility.force_include());
    let names = patterns.map(|pattern| {
        let name = pattern.rsplit('/').next().unwrap_or(pattern);
        let name = name.replace(['*', '?'], "x");
        let Some((start, rest)) = name.split_once('{') else {
            return name;
        };
        let (choices, end) = rest.split_once('}').unwrap_or((rest, ""));
        let first = choices.split(',').next().unwrap_or(choices);
        format!("{start}{first}{end}")
    });
    names.chain(std::iter::once("x".to_owned()))
}

/// The rules that say what `state` shows: those its saved files were selected by, those the
/// checkout published, or else those the checkout holds now.
fn rules(
    state: &SelectedSide,
    reads: ComparedReads<'_>,
    limits: WorkspaceIndexLimits,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Arc<WorkspaceSourcePolicy>, RiftError> {
    let published = || {
        reads
            .of(&state.root)
            .and_then(ReadService::source_policy_handle)
    };
    if let Some(policy) = state.policy.clone().or_else(published) {
        return Ok(policy);
    }
    Ok(Arc::new(
        WorkspaceSourcePolicy::build_with_languages_cancellable(
            &state.root,
            limits,
            &state.visibility,
            &state.inclusion,
            &state.languages,
            cancelled,
        )?,
    ))
}
