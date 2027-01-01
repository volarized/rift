//! The live files and folders that cannot be read, one record each.

use std::collections::BTreeSet;
use std::fs::File;

use rift_core::{GitBlobId, ProjectPath};
use rift_error::RiftError;
use rift_index::WorkspaceIndexWarning;
use rift_protocol::change::{ChangeKind, ContributionChange};

use super::{ComparedRows, Comparison, SelectedSide, Side, Stamp};

/// The live files and folders that a comparison cannot read, in order.
#[derive(Default)]
pub(super) struct Unreadable {
    /// The folders that hold a compared file.
    folders: BTreeSet<String>,
    /// The compared files outside these folders that are not shown to be unchanged.
    files: Vec<String>,
}

impl Unreadable {
    /// What of the compared `paths` cannot be read in the two `states`, which `sides` were read
    /// from. A file whose stat record still names the content of the other state is left out.
    pub(super) fn of(
        paths: &BTreeSet<String>,
        states: [&SelectedSide; 2],
        sides: [&Side<'_>; 2],
    ) -> Self {
        let [before, after] = states;
        if before.is_same_live(after) {
            return Self {
                folders: BTreeSet::new(),
                files: Vec::new(),
            };
        }
        let folders = closed_folders(paths, states, sides);
        let is_closed = |path: &str| {
            let mut stamps = states.iter().filter_map(|state| state.identities.get(path));
            stamps.any(|stamp| *stamp == Stamp::Unknown)
        };
        let files = paths
            .iter()
            .filter(|path| is_closed(path) && !is_in(path, &folders))
            .filter(|path| {
                let known = known_blob(before, path, after);
                known.is_none() || known != known_blob(after, path, before)
            })
            .cloned()
            .collect();
        Self { folders, files }
    }

    /// One warning for each folder.
    pub(super) fn folder_warnings(&self) -> Result<Vec<WorkspaceIndexWarning>, RiftError> {
        let folders = self.folders.iter();
        folders
            .map(|folder| {
                ProjectPath::new(folder.clone()).map(WorkspaceIndexWarning::UnreadableFolder)
            })
            .collect()
    }

    /// One record for each of the `closed` folders that is not named yet.
    pub(super) fn further_folders(&self, closed: &BTreeSet<String>) -> Vec<ContributionChange> {
        closed
            .iter()
            .filter(|folder| !self.names(folder))
            .map(|folder| folder_record(folder))
            .collect()
    }

    /// Whether `path` is one of the folders or lies in one.
    pub(super) fn names(&self, path: &str) -> bool {
        self.folders.contains(path) || is_in(path, &self.folders)
    }

    /// One record for each folder and then for each file. A file is added or removed where the
    /// other side of `compared` is known to lack it, and has no record where the rules of that
    /// side leave it out.
    pub(super) fn changes(
        &self,
        compared: &Comparison<'_>,
        rows: &ComparedRows<'_>,
    ) -> Result<Vec<ContributionChange>, RiftError> {
        let folders = self.folders.iter().map(|path| folder_record(path));
        let mut changes = folders.collect::<Vec<_>>();
        let [before, after] = &compared.states;
        for path in &self.files {
            let file = ProjectPath::new(path.clone())?;
            let has = |state: &SelectedSide| state.identities.contains_key(path);
            let lacking = match (has(before), has(after)) {
                (false, _) => Some((&compared.before, &rows.before.coverage, ChangeKind::Added)),
                (_, false) => Some((&compared.after, &rows.after.coverage, ChangeKind::Removed)),
                _ => None,
            };
            let kind = match lacking {
                Some((side, ..)) if side.leaves_out(&file) => continue,
                Some((side, coverage, kind)) if side.covers(&file, coverage) => kind,
                _ => ChangeKind::Unreadable,
            };
            changes.push(ContributionChange {
                unreadable_file: Some(path.clone()),
                ..record(kind)
            });
        }
        Ok(changes)
    }
}

/// The record of a closed folder.
fn folder_record(path: &str) -> ContributionChange {
    ContributionChange {
        unreadable_folder: Some(path.to_owned()),
        ..record(ChangeKind::Unreadable)
    }
}

/// A record of `kind` that names nothing yet.
pub(super) const fn record(kind: ChangeKind) -> ContributionChange {
    ContributionChange {
        kind,
        before: None,
        after: None,
        submodule: None,
        unreadable_file: None,
        unreadable_folder: None,
    }
}

/// The folders of `states` that cannot be read and hold a file that both `sides` show: one of the
/// compared `paths`, or one that Git's index names there.
fn closed_folders(
    paths: &BTreeSet<String>,
    states: [&SelectedSide; 2],
    sides: [&Side<'_>; 2],
) -> BTreeSet<String> {
    let is_shown = |path: &str| {
        ProjectPath::new(path).is_ok_and(|path| !sides.iter().any(|side| side.leaves_out(&path)))
    };
    let mut named = BTreeSet::new();
    for state in states {
        for folder in &state.closed {
            let prefix = format!("{folder}/");
            let compared = paths
                .range(prefix.clone()..)
                .map(String::as_str)
                .take_while(|path| path.starts_with(&prefix));
            let snapshot = state.snapshot.iter();
            let staged = snapshot.flat_map(|snapshot| snapshot.files_below(folder));
            if compared.chain(staged).any(is_shown) {
                named.insert(folder.clone());
            }
        }
    }
    named
}

/// Whether `path` lies in one of `folders`.
fn is_in(path: &str, folders: &BTreeSet<String>) -> bool {
    path.match_indices('/')
        .any(|(end, _)| folders.contains(&path[..end]))
}

/// The blob that the file of `side` at `path` is known to hold, which `other` can store under
/// another name. No content is read.
fn known_blob(side: &SelectedSide, path: &str, other: &SelectedSide) -> Option<GitBlobId> {
    let stamp = *side.identities.get(path)?;
    if let Stamp::Blob(blob) = stamp {
        return Some(blob);
    }
    let snapshot = side.snapshot.as_ref()?;
    let name = other.stored_name(path);
    let file = side.root.join(side.stored_name(path));
    let proven = if stamp == Stamp::Unknown {
        snapshot.closed_blob(name, &file)
    } else {
        snapshot.blob(name, &File::open(&file).ok()?)
    };
    match Stamp::from(proven?) {
        Stamp::Blob(blob) => Some(blob),
        Stamp::Stat(_) | Stamp::Unknown => None,
    }
}
