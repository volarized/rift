//! Compared saved files in the form Git stores them.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rift_core::{FileStat, ProjectPath};
use rift_error::{RiftError, errors};
use rift_history::{GitIndexSnapshot, Repository, WorkingForm};
use rift_index::{TextSourceFile, WorkspaceIndex, WorkspaceSourcePolicy};

use super::WorkingFile;

/// The longest step a file system records times in, with room for its clock to lag behind.
const FILE_TIME_STEP_MAX: Duration = Duration::from_secs(2);

/// The saved files of one side.
#[derive(Clone, Copy)]
pub(super) struct SavedFiles<'a> {
    pub(super) index: &'a WorkspaceIndex,
    pub(super) policy: &'a WorkspaceSourcePolicy,
    /// Whether `index` was built before the comparison began.
    pub(super) is_published: bool,
}

impl SavedFiles<'_> {
    /// Refuses the file at `path` when it is not the one the index holds, by its stat record.
    fn check(&self, path: &ProjectPath) -> Result<(), RiftError> {
        let is_held = self.index.observed_record(self.policy, path)? == self.index.record(path);
        check(is_held, &self.index.root().join(path.as_str()))
    }

    /// As [`Self::check`], for the attribute file at `path`, which was `found` there: a folder of
    /// that name is no file.
    fn check_rules(&self, path: &ProjectPath, found: Option<FileStat>) -> Result<(), RiftError> {
        if found.is_some() {
            return self.check(path);
        }
        let is_held = self.index.record(path).is_none();
        check(is_held, &self.index.root().join(path.as_str()))
    }
}

/// What decides the stored form of the compared files beside their bytes, as it was before they
/// were read.
pub(super) struct StoredForms {
    repository: Repository,
    /// When the question was asked.
    asked: SystemTime,
    /// Each attribute file Git reads for them, with the stat record of the file found there.
    attributes: BTreeMap<PathBuf, Option<FileStat>>,
}

impl StoredForms {
    /// The rules for the files at `paths` of the checkout at `root`, for a question `asked` at
    /// this time.
    pub(super) fn of(
        (root, asked): (&Path, SystemTime),
        paths: &BTreeSet<String>,
    ) -> Result<Self, RiftError> {
        let repository = Repository::open(root)?;
        let files = repository.attribute_files(paths.iter().map(String::as_str))?;
        let attributes = files
            .into_iter()
            .map(|file| {
                let stat = found_stat(&file);
                (file, stat)
            })
            .collect();
        Ok(Self {
            repository,
            asked,
            attributes,
        })
    }

    /// Each file at `paths` that Git stores with other bytes than `saved` holds, by its path. The
    /// value is empty where a filter or an encoding hides those bytes.
    ///
    /// # Errors
    ///
    /// Refuses with `workspace_changed_during_capture` when the rules or a file moved, so that
    /// the forms can be those of two states.
    pub(super) fn read(
        &self,
        saved: SavedFiles<'_>,
        paths: &BTreeSet<String>,
        snapshot: Option<&GitIndexSnapshot>,
    ) -> Result<BTreeMap<String, Option<WorkingFile>>, RiftError> {
        let index = saved.index;
        let mut forms = match snapshot {
            Some(snapshot) => self.repository.working_forms_at(snapshot)?,
            None => self.repository.working_forms()?,
        };
        let mut stored = BTreeMap::new();
        let mut converted = Vec::new();
        for path in paths {
            let project_path = ProjectPath::new(path.clone())?;
            let Some(source) = index.text_file(&project_path).map(TextSourceFile::content) else {
                continue;
            };
            let file = index.file(&project_path);
            let form = forms.repository_form(path, source.as_bytes())?;
            converted.push((project_path, forms.has_read_index()));
            let working = match form {
                // The index holds the declarations of these bytes.
                WorkingForm::Converted(bytes) if bytes == source.as_bytes() => continue,
                WorkingForm::Converted(bytes) => WorkingFile::parse(index, file, bytes),
                WorkingForm::Filtered { .. } | WorkingForm::Encoded { .. } => None,
            };
            stored.insert(path.clone(), working);
        }
        let are_rules_later = self.check_attributes(saved, &converted)?;
        // Git's index is read later than the files. The entry of a file that did not move since
        // stood beside the bytes that are compared, and so did later rules.
        for (path, by_entry) in &converted {
            if *by_entry || are_rules_later {
                saved.check(path)?;
            }
        }
        Ok(stored)
    }

    /// Refuses the attribute files above the `converted` files that moved since [`Self::of`], or
    /// since `saved` was published where it holds them. Answers whether another one was written
    /// since the question was asked.
    ///
    /// A path that is compared for the other side alone names no attributes of a saved file.
    fn check_attributes(
        &self,
        saved: SavedFiles<'_>,
        converted: &[(ProjectPath, bool)],
    ) -> Result<bool, RiftError> {
        let paths = converted.iter().map(|(path, _)| path.as_str());
        let mut are_later = false;
        for file in &self.repository.attribute_files(paths)? {
            let found = found_stat(file);
            check(self.attributes.get(file) == Some(&found), file)?;
            let held = path_below(saved.index.root(), file)
                .filter(|_| saved.is_published && saved.policy.visible(file))
                .filter(|_| is_spelled_so(file));
            match held {
                Some(path) if saved.policy.selects(&path)? => saved.check_rules(&path, found)?,
                _ => are_later |= is_written_since(file, self.asked),
            }
        }
        Ok(are_later)
    }
}

fn check(is_same: bool, file: &Path) -> Result<(), RiftError> {
    if is_same {
        return Ok(());
    }
    errors::index::workspace_changed_during_capture()
        .path(file)
        .fail()
}

/// The stat record of the file at `path`, and none when no file is found there.
pub(super) fn found_stat(path: &Path) -> Option<FileStat> {
    let metadata = std::fs::metadata(path).ok()?;
    metadata.is_file().then(|| FileStat::of(&metadata))
}

/// Whether the file at `path` has this name on the disk, or none is there. A file system that
/// ignores case finds it under others too, and the index holds it under its own alone.
fn is_spelled_so(path: &Path) -> bool {
    std::fs::canonicalize(path).map_or(true, |found| found.file_name() == path.file_name())
}

/// Whether the file at `path`, or a link there, can have been written or removed since `asked`.
/// The folder it was in tells of a file that is not there.
fn is_written_since(path: &Path, asked: SystemTime) -> bool {
    let nearest = path
        .ancestors()
        .find_map(|place| std::fs::metadata(place).ok());
    let found = [std::fs::symlink_metadata(path).ok(), nearest];
    let changed = found.iter().flatten().filter_map(last_change).max();
    let age = changed.and_then(|changed| asked.duration_since(changed).ok());
    age.is_none_or(|age| age <= FILE_TIME_STEP_MAX)
}

/// The status change time in whole seconds: a file moved into its place keeps the time of its
/// last write.
#[cfg(unix)]
fn last_change(metadata: &Metadata) -> Option<SystemTime> {
    use std::os::unix::fs::MetadataExt as _;

    let seconds = u64::try_from(metadata.ctime()).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

#[cfg(not(unix))]
fn last_change(metadata: &Metadata) -> Option<SystemTime> {
    metadata.modified().ok()
}

/// The project path of `file`, and none for one that is not below `root`.
fn path_below(root: &Path, file: &Path) -> Option<ProjectPath> {
    let names = file.strip_prefix(root).ok()?.iter();
    let names = names
        .map(|name| name.to_str())
        .collect::<Option<Vec<_>>>()?;
    ProjectPath::new(names.join("/")).ok()
}
