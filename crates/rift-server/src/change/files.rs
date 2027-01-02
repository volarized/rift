//! The files that differ between two states and that the listed symbols do not show in full.

use std::collections::BTreeMap;

use rift_core::{FileStat, ProjectPath};
use rift_error::RiftError;
use rift_history::{Repository, TreeFile, WorkingForms, saved_bytes};
use rift_protocol::change::{ChangeIdentity, ChangeKind, ContributionChange};
use rift_syntax::ByteRange;

use super::reexports::NameChange;
use super::stored_forms::found_stat;
use super::unreadable::{Unreadable, record};
use super::{ComparedRows, Comparison, SelectedSide, Side, Stamp, go_on};

/// The ranges of the listed changes by the file they are in.
type Listed<'a> = BTreeMap<&'a str, Vec<ByteRange>>;

/// One record for each file that differs between the two states of `compared`, unless the changes
/// listed from `rows` and `names` hold all of its text that does. The caller orders these records
/// with the declarations. A file that cannot be compared has no record and is logged.
///
/// # Errors
/// Refuses files and objects that cannot be read, and returns an error once `cancelled` answers
/// true.
pub(super) fn changed(
    compared: &Comparison<'_>,
    (rows, names): (&ComparedRows<'_>, &[NameChange<'_>]),
    bytes_max: usize,
    cancelled: &dyn Fn() -> bool,
) -> Result<Vec<(ProjectPath, ContributionChange)>, RiftError> {
    let states = &compared.states;
    if states[0].is_same_live(&states[1]) {
        return Ok(Vec::new());
    }
    let is_paired = states[0].repository == states[1].repository;
    let [left, right] = listed(rows, names);
    let before = Held::new(&compared.before, &states[0], left);
    let after = Held::new(&compared.after, &states[1], right);
    let saved = states.iter().find(|state| state.selected.is_none());
    let saved = saved
        .map(|state| Ok::<_, RiftError>((state, Repository::open(&state.root)?)))
        .transpose()?;
    let mut bytes = SavedBytes {
        saved: saved.as_ref().map(|(state, opened)| (*state, opened)),
        forms: None,
        bytes_max,
    };
    let mut changes = Vec::new();
    let paths = before.side.paths.union(&after.side.paths);
    let ordinary = paths.map(|path| (path, false));
    let files_only = compared.files_only.iter().map(|path| (path, true));
    for (path, file_only) in ordinary.chain(files_only) {
        go_on(cancelled)?;
        let file = ProjectPath::new(path.clone())?;
        let stamps = (
            before.stamp(&file, after.state, file_only)?,
            after.stamp(&file, before.state, file_only)?,
        );
        let kinds = match stamps {
            // A file that cannot be read is named by its own record.
            (Some(Stamp::Unknown), _) | (_, Some(Stamp::Unknown)) => continue,
            (Some(was), Some(is)) if is_paired => {
                let differs = bytes.differ([&before, &after], (was, is), &file)?;
                if differs.is_none() {
                    rift_tracing::warn!(
                        component = "change",
                        operation = "change.compare",
                        path = %path,
                        "the file cannot be compared and is not listed"
                    );
                }
                [
                    differs.unwrap_or(false).then_some(ChangeKind::Modified),
                    None,
                ]
            }
            (was, is) => {
                let unreadable = &compared.unreadable;
                let is_gone = was.is_some() && (is.is_some() || after.lacks(&file, unreadable));
                let is_new = is.is_some() && (was.is_some() || before.lacks(&file, unreadable));
                [
                    is_gone.then_some(ChangeKind::Removed),
                    is_new.then_some(ChangeKind::Added),
                ]
            }
        };
        for kind in kinds.into_iter().flatten() {
            let sides = [
                (kind != ChangeKind::Added).then_some(&before),
                (kind != ChangeKind::Removed).then_some(&after),
            ];
            let change = file_record(kind, sides, &file)?;
            changes.extend(change.map(|change| (file.clone(), change)));
        }
    }
    Ok(changes)
}

/// The ranges that the listed changes have on each side.
fn listed<'a>(rows: &'a ComparedRows<'_>, names: &'a [NameChange<'_>]) -> [Listed<'a>; 2] {
    let mut listed = [Listed::new(), Listed::new()];
    let changes = rows.changes.iter().filter(|change| change.kind.is_some());
    let declared = changes.map(|change| {
        [
            change.before.map(|position| &rows.before.rows[position]),
            change.after.map(|position| &rows.after.rows[position]),
        ]
        .map(|row| row.map(|row| (row.matched.file.path(), row.matched.symbol.range)))
    });
    let names = names.iter().filter(|change| change.kind.is_some());
    for places in declared.chain(names.map(NameChange::ranges)) {
        for (listed, place) in listed.iter_mut().zip(places) {
            if let Some((path, range)) = place {
                listed.entry(path.as_str()).or_default().push(range);
            }
        }
    }
    listed
}

/// Whether the listed changes hold all the text in which the file at `path` differs between the
/// `sides` that have it. White space, commas and semicolons between them do not count.
fn is_shown(sides: [Option<&Held<'_>>; 2], path: &ProjectPath) -> bool {
    let is_listed = |side: &&Held<'_>| side.listed.contains_key(path.as_str());
    if !sides.iter().flatten().any(is_listed) {
        return false;
    }
    let [before, after] =
        sides.map(|side| side.map_or_else(|| Some(Vec::new()), |side| side.unlisted(path)));
    before.is_some() && before == after
}

/// The record of the file at `path`, whose sources name no range; none where the listed changes
/// show it.
fn file_record(
    kind: ChangeKind,
    sides: [Option<&Held<'_>>; 2],
    path: &ProjectPath,
) -> Result<Option<ContributionChange>, RiftError> {
    if is_shown(sides, path) {
        return Ok(None);
    }
    let identity = |side: &Held<'_>| {
        Ok::<_, RiftError>(ChangeIdentity {
            fqdn: None,
            source: side.side.selector.source(path.as_str())?,
            line: None,
            binding: None,
        })
    };
    let [before, after] = sides.map(|side| side.map(identity).transpose());
    Ok(Some(ContributionChange {
        before: before?,
        after: after?,
        ..record(kind)
    }))
}

/// One side of a comparison with its state and the ranges listed from it.
struct Held<'a> {
    side: &'a Side<'a>,
    state: &'a SelectedSide,
    listed: Listed<'a>,
}

impl<'a> Held<'a> {
    const fn new(side: &'a Side<'a>, state: &'a SelectedSide, listed: Listed<'a>) -> Self {
        Self {
            side,
            state,
            listed,
        }
    }

    /// What this side has at `path`, which `other` can store under another name; none where it
    /// has no file.
    fn stamp(
        &self,
        path: &ProjectPath,
        other: &SelectedSide,
        file_only: bool,
    ) -> Result<Option<Stamp>, RiftError> {
        if !file_only && !self.side.paths.contains(path.as_str()) {
            return Ok(None);
        }
        let state = self.state;
        if let Some(stamp) = state.identities.get(path.as_str()) {
            return Ok(Some(*stamp));
        }
        let name = other.stored_name(path.as_str());
        // Not known are the saved files that neither a language nor the text selection takes, and
        // one without text whose name on the disk is spelled in another form.
        let is_known = match &state.policy {
            Some(policy) => name == path.as_str() && policy.selects(path)?,
            None => true,
        };
        if is_known {
            return Ok(None);
        }
        let file = state.root.join(name);
        let found = std::fs::symlink_metadata(&file).ok();
        let Some(metadata) = found.filter(std::fs::Metadata::is_file) else {
            return Ok(None);
        };
        let snapshot = state.snapshot.as_ref();
        let proven = snapshot.and_then(|snapshot| snapshot.blob_at(name, &file));
        let stat = || Stamp::Stat(FileStat::of(&metadata));
        Ok(Some(proven.map_or_else(stat, Stamp::from)))
    }

    /// Whether it is certain that this side, which names no file at `path`, has none there.
    fn lacks(&self, path: &ProjectPath, unreadable: &Unreadable) -> bool {
        let selected = self.side.selected.as_ref();
        !self.side.leaves_out(path)
            && selected.is_none_or(|selected| selected.covers(path.as_str()))
            && !unreadable.names(path.as_str())
    }

    /// Whether the file saved as `name` is not the one with this `stamp` any more. The stamp of
    /// one that the index holds can be that of another checkout, so it is passed over.
    fn has_moved(&self, path: &ProjectPath, name: &str, stamp: Stamp) -> bool {
        let is_held = self.side.index.index().text_file(path).is_some();
        let Stamp::Stat(stat) = stamp else {
            return false;
        };
        !is_held && found_stat(&self.state.root.join(self.state.stored_name(name))) != Some(stat)
    }

    /// The compared text of the file at `path`, in the form Git stores where the other side is
    /// one of Git; none where the index holds none.
    fn text(&self, path: &ProjectPath) -> Option<&str> {
        match self.side.working.get(path.as_str()) {
            Some(working) => working.as_ref().map(|working| working.text.as_str()),
            None => self.source(path),
        }
    }

    fn source(&self, path: &ProjectPath) -> Option<&str> {
        let file = self.side.index.index().text_file(path)?;
        Some(file.content())
    }

    /// Text outside the listed ranges. Only a separator beside a listed range
    /// can belong to that range. Keep punctuation and spaces inside the remaining text.
    fn unlisted(&self, path: &ProjectPath) -> Option<Vec<u8>> {
        let text = self.source(path)?.as_bytes();
        let mut listed = self.listed.get(path.as_str()).cloned().unwrap_or_default();
        listed.sort_by_key(|range| range.start);
        let mut unlisted = Vec::new();
        let mut position = 0;
        let mut append = |start: usize, end: usize| -> Option<()> {
            let mut gap = text.get(start..end)?.trim_ascii();
            if start != 0
                && let [b',' | b';', rest @ ..] = gap
            {
                gap = rest.trim_ascii_start();
            }
            unlisted.extend_from_slice(gap);
            Some(())
        };
        for range in listed {
            let start = usize::try_from(range.start).ok()?.max(position);
            append(position, start)?;
            position = usize::try_from(range.end).ok()?.max(start);
        }
        append(position, text.len())?;
        Some(unlisted)
    }
}

/// Compares the files that no stamp tells apart by what they hold.
struct SavedBytes<'a> {
    /// The state of saved files with its repository, if one side is such a state.
    saved: Option<(&'a SelectedSide, &'a Repository)>,
    forms: Option<WorkingForms<'a>>,
    bytes_max: usize,
}

impl SavedBytes<'_> {
    /// Whether the file at `path` differs between two `sides` that have it with these stamps;
    /// none where that cannot be told. A file is read only if a side holds none of its text. One
    /// that is saved again meanwhile is an edited one: the bytes read are those of another state,
    /// and a file that is written all the time must not refuse the comparison.
    fn differ(
        &mut self,
        sides: [&Held<'_>; 2],
        (was, is): (Stamp, Stamp),
        path: &ProjectPath,
    ) -> Result<Option<bool>, RiftError> {
        if was == is {
            return Ok(Some(false));
        }
        if matches!((was, is), (Stamp::Blob(_), Stamp::Blob(_))) {
            return Ok(Some(true));
        }
        if let [Some(before), Some(after)] = sides.map(|side| side.text(path)) {
            return Ok(Some(before != after));
        }
        let committed = sides
            .iter()
            .find_map(|side| side.state.files.get(path.as_str()));
        let differs = match committed {
            Some(committed) => self.differs_from(committed)?,
            None => self.saved_differ(sides, path.as_str()),
        };
        let name = path.as_str();
        let mut stamped = sides.into_iter().zip([was, is]);
        let has_moved = stamped.any(|(side, stamp)| side.has_moved(path, name, stamp));
        Ok(if has_moved { Some(true) } else { differs })
    }

    /// Whether the saved file differs from the `committed` one.
    fn differs_from(&mut self, committed: &TreeFile) -> Result<Option<bool>, RiftError> {
        let Some((state, repository)) = self.saved else {
            return Ok(None);
        };
        let name = state.stored_name(committed.path());
        let file = state.root.join(name);
        let compared = (name, committed);
        let differs = repository.saved_file_differs(compared, self.bytes_max, &mut self.forms)?;
        let is_resized = || {
            let snapshot = state.snapshot.as_ref();
            snapshot.is_some_and(|snapshot| snapshot.is_resized(name, committed.blob(), &file))
        };
        Ok(differs.or_else(|| is_resized().then_some(true)))
    }

    /// Whether the files that two checkouts hold at `path` differ.
    fn saved_differ(&self, sides: [&Held<'_>; 2], path: &str) -> Option<bool> {
        let [before, after] = sides.map(|side| side.state.root.join(side.state.stored_name(path)));
        let length = std::fs::metadata(&before).ok()?.len();
        if length != std::fs::metadata(&after).ok()?.len() {
            return Some(true);
        }
        Some(saved_bytes(&before, self.bytes_max)? != saved_bytes(&after, self.bytes_max)?)
    }
}
