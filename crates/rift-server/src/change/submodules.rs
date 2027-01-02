//! The submodules that differ between two states, one record each.

use std::collections::BTreeSet;
use std::sync::Arc;

use rift_error::RiftError;
use rift_history::{RecordedSubmodules, Repository, ResolvedRevision};
use rift_index::{WorkspaceIndexLimits, WorkspaceSourcePolicy};
use rift_protocol::change::{ChangeKind, ContributionChange, SubmoduleChange};

use super::unreadable::Unreadable;
use super::{ComparedReads, SelectedSide, closed_folder_of, go_on};
use crate::read::ReadService;

const OPERATION: &str = "change.submodules";

/// Most checkouts of submodules that cannot be compared one process writes to its log.
const UNREAD_LOGGED_MAX: usize = 256;

static UNREAD: rift_tracing::Mentions = rift_tracing::Mentions::new(OPERATION, UNREAD_LOGGED_MAX);

/// Whether `path` is a file inside one of `submodules`.
pub(super) fn is_below(path: &str, submodules: &RecordedSubmodules) -> bool {
    !submodules.is_empty()
        && path
            .match_indices('/')
            .any(|(end, _)| submodules.contains_key(&path[..end]))
}

/// One record for each submodule whose commit differs between the two `states` or that holds
/// edited files, ordered by path. A submodule that the rules of either state hide has none, and
/// is named nowhere. Before them stands one for each closed folder that hides a submodule, unless
/// `unreadable` names it.
///
/// # Errors
/// Refuses rules that cannot be read, and returns an error once `cancelled` answers true.
pub(super) fn compare(
    states: &[SelectedSide; 2],
    unreadable: &Unreadable,
    reads: ComparedReads<'_>,
    limits: WorkspaceIndexLimits,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Vec<ContributionChange>, RiftError> {
    let [before, after] = states;
    if before.is_same_live(after) {
        return Ok(Vec::new());
    }
    let paths = before
        .submodules
        .keys()
        .chain(after.submodules.keys())
        .collect::<BTreeSet<_>>();
    let mut changes = Vec::new();
    let mut closed = BTreeSet::new();
    let mut built = None;
    let mut left_missing = super::sparse::MissingFolders::new(&before.root);
    let mut right_missing = super::sparse::MissingFolders::new(&after.root);
    for path in paths {
        go_on(cancelled)?;
        if before.outside_sparse_checkout(path, after, &mut left_missing)
            || after.outside_sparse_checkout(path, before, &mut right_missing)
        {
            continue;
        }
        let (left, right) = (Child::of(before, path), Child::of(after, path));
        let is_moved = left.commit != right.commit;
        if !is_moved && left.is_as_recorded() && right.is_as_recorded() {
            continue;
        }
        // Rules that are not at hand take a walk of the checkout.
        let rules: &Rules = match &mut built {
            Some(rules) => rules,
            unbuilt => unbuilt.insert(both_rules(states, reads, limits, cancelled)?),
        };
        if !is_shown(states, [&left, &right], path, rules, cancelled)? {
            continue;
        }
        if left.closed.is_some() || right.closed.is_some() {
            closed.extend([left.closed, right.closed].into_iter().flatten());
            continue;
        }
        let is_edited = |child: &Child, state, rules: &WorkspaceSourcePolicy| {
            child.is_edited(state, path, rules, limits.file_bytes_max(), cancelled)
        };
        let is_left_edited = is_edited(&left, before, &rules[0])?;
        let change = SubmoduleChange {
            path: path.clone(),
            edited_files: is_edited(&right, after, &rules[1])? || is_left_edited,
            before: left.commit,
            after: right.commit,
        };
        if !is_moved && !change.edited_files {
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
            unreadable_file: None,
            unreadable_folder: None,
        });
    }
    let mut records = unreadable.further_folders(&closed);
    records.append(&mut changes);
    Ok(records)
}

/// What a state holds of one submodule.
struct Child {
    /// The recorded commit, or for live files the one that is checked out.
    commit: Option<String>,
    /// The checkout beside live files with the commit its `HEAD` names, or why neither can be
    /// read. As for Git, a folder with nothing checked out holds the recorded commit unedited.
    checkout: Option<Result<(Repository, ResolvedRevision), RiftError>>,
    /// The folder of the live files that this process cannot open: that of the submodule or one
    /// above it. What is checked out there is not known.
    closed: Option<String>,
}

impl Child {
    /// What `state` holds of the submodule at `path`. The log names no failure yet.
    fn of(state: &SelectedSide, path: &str) -> Self {
        let recorded = state.submodules.get(path).cloned();
        if recorded.is_none() || state.selected.is_some() {
            return Self {
                commit: recorded,
                checkout: None,
                closed: None,
            };
        }
        if let Some(folder) = closed_folder_of(&state.root, &format!("{path}/.git")) {
            return Self {
                commit: recorded,
                checkout: None,
                closed: Some(folder),
            };
        }
        let opened = rift_history::saved_submodule(&state.root, path).transpose();
        let checkout = opened.map(|opened| -> Result<_, RiftError> {
            let repository = opened?;
            let head = repository.resolve("HEAD")?;
            Ok((repository, head))
        });
        let commit = match &checkout {
            Some(Ok((_, head))) => Some(head.commit_id()),
            _ => recorded,
        };
        Self {
            commit,
            checkout,
            closed: None,
        }
    }

    /// Whether the state holds the recorded commit and nothing else.
    const fn is_as_recorded(&self) -> bool {
        self.checkout.is_none() && self.closed.is_none()
    }

    /// The repository opened for live files.
    fn repository(&self) -> Option<&Repository> {
        let (repository, _) = self.checkout.as_ref()?.as_ref().ok()?;
        Some(repository)
    }

    /// Whether a saved file that `rules` show differs from the commit. The log names once a
    /// submodule for which that cannot be told.
    fn is_edited(
        &self,
        state: &SelectedSide,
        path: &str,
        rules: &WorkspaceSourcePolicy,
        bytes_max: usize,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool, RiftError> {
        let folder = state.root.join(path);
        let edited = match &self.checkout {
            None => return Ok(false),
            Some(Err(error)) => Err(error.slug()),
            Some(Ok((repository, head))) => {
                let start = format!("{path}/");
                let inside = state.inside.range(start.clone()..);
                let known = inside
                    .map_while(|(file, _)| file.strip_prefix(&start))
                    .collect::<Vec<_>>();
                let is_visible = |file: &str| rules.visible(&folder.join(file));
                repository
                    .holds_edits(head, &known, &is_visible, bytes_max, cancelled)
                    .map_err(|error| error.slug())
            }
        };
        go_on(cancelled)?;
        Ok(edited.unwrap_or_else(|reason| {
            // The detail of the error can name a file that the rules hide.
            if UNREAD.first(&folder.display().to_string()) {
                rift_tracing::warn!(
                    component = "change",
                    operation = OPERATION,
                    submodule = path,
                    reason = %reason,
                    "the live files of a submodule cannot be compared with its commit"
                );
            }
            false
        }))
    }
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
    children: [&Child; 2],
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
        // A question that nobody waits for ends at the next file.
        let shows = |child: &Repository| child.stages_file(&|file| cancelled() || is_visible(file));
        // The live files of either state can have opened the checkout that both share.
        let opened = states
            .iter()
            .zip(children)
            .filter(|(other, _)| other.root == state.root)
            .find_map(|(_, child)| child.repository());
        let staged = match opened {
            Some(child) => shows(child),
            None => rift_history::saved_submodule(&state.root, path)
                .ok()
                .flatten()
                .and_then(|child| shows(&child)),
        };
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
