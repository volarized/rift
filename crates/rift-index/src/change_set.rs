//! Which visible files one workspace publication replaces.
//!
//! A filesystem event names paths, and a change tool knows the paths it wrote. Both
//! arrive here as observations, and this module turns them into the value the workspace
//! index and the lexical index both consume: one [`ChangeSet`] naming exactly the files
//! whose captured identities differ from the published ones.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

pub use rift_analysis::FileKey;
use rift_core::{FileState, ProjectPath};

use crate::WorkspaceIndexWarning;

/// What one path holds, as a change set compares an observation with a publication: the
/// identity key of the file there, or the warning naming a file left out before it was
/// keyed.
///
/// An identity key names the content without hashing it: a committed blob, a stat the
/// build proved, or a captured working-tree stat record. A file past the per-file byte bound has no key, and neither has a path
/// that holds no file. The warning is what tells the two apart, so a left-out file that is
/// deleted is a removal and one still on disk is not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileRecord {
    /// The file at the path, as its identity key with its executable bit.
    Identity(FileState),
    /// A file at the path left out of the index before it was keyed, and the warning
    /// naming why.
    LeftOut(WorkspaceIndexWarning),
}

/// How one observed path differs from the publication it was compared against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathChange {
    /// The publication holds no file at this path and the filesystem now does.
    Added,
    /// Both hold a file at this path, and their captured identities differ.
    Modified,
    /// The publication holds a file at this path and the filesystem no longer does,
    /// or the workspace's policy no longer includes it.
    Removed,
    /// The file kept changing during capture. Remove its old entries and name it.
    Rewritten,
}

/// The observed paths one rebuild replaces, each classified exactly once.
///
/// Keying by path is what keeps the classes disjoint: a path the resolution saw
/// twice keeps its first classification rather than landing in two sets whose readers
/// would then disagree about what to reparse.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathChanges(BTreeMap<ProjectPath, PathChange>);

impl PathChanges {
    /// Whether no observed path differed from the publication.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// How `path` is classified, or nothing when no observation moved it.
    #[must_use]
    pub fn get(&self, path: &ProjectPath) -> Option<PathChange> {
        self.0.get(path).copied()
    }

    /// How many paths this rebuild replaces.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Every classified path with its classification, in project-path order.
    pub fn iter(&self) -> impl Iterator<Item = (&ProjectPath, PathChange)> {
        self.0.iter().map(|(path, change)| (path, *change))
    }

    /// The paths whose current bytes the rebuild reads: added and modified alike.
    pub fn indexed(&self) -> impl Iterator<Item = &ProjectPath> {
        self.paths_where(|change| matches!(change, PathChange::Added | PathChange::Modified))
    }

    /// Every classified path, whose previous entries the rebuild replaces outright.
    ///
    /// All classes belong here, added paths included. A rebuild that named a path
    /// writes what it read there and nothing else, so a store that already holds entries
    /// under that path - because a superseded rebuild for the same tree reached it first -
    /// is replaced rather than added to. That is what makes one change set's write
    /// repeatable: applying it twice leaves exactly what applying it once left.
    pub fn paths(&self) -> impl Iterator<Item = &ProjectPath> {
        self.0.keys()
    }

    fn paths_where(
        &self,
        accepts: impl Fn(PathChange) -> bool,
    ) -> impl Iterator<Item = &ProjectPath> {
        self.0
            .iter()
            .filter(move |(_, change)| accepts(**change))
            .map(|(path, _)| path)
    }

    /// Classifies `observed` against the records `published` answers with.
    ///
    /// Each observation carries the path's current record, or nothing when the path holds
    /// no file the workspace includes - a deleted file and one the policy stopped
    /// including are the same removal to the index. An observation whose record equals the
    /// published one is dropped. A changed stat or executable bit requires a reparse,
    /// including a touch or replacement whose bytes happen to be equal. A file left out
    /// under the same warning on both sides is dropped
    /// too, and a left-out file that is gone is removed, which is what drops its warning.
    ///
    /// Work is one lookup per observation, so the caller's own bound on how many paths it
    /// retains bounds this.
    pub fn resolve(
        observed: impl IntoIterator<Item = (ProjectPath, Option<FileRecord>)>,
        published: impl Fn(&ProjectPath) -> Option<FileRecord>,
    ) -> Self {
        let mut changes = Self::default();
        for (path, current) in observed {
            let Some(change) = classify(published(&path), current) else {
                continue;
            };
            changes.classify(path, change);
        }
        changes
    }

    /// Classifies one whole capture against one whole publication.
    ///
    /// Unlike [`Self::resolve`], which answers for the paths an observation named, this
    /// walks both sets: a path only the publication holds is removed, and a path only the
    /// capture holds is added. A request that captured the tree itself uses this, because
    /// its capture already read every visible file.
    #[must_use]
    pub fn between<K: Clone + PartialEq>(
        published: &WorkspaceFileKeys<K>,
        captured: &WorkspaceFileKeys<K>,
    ) -> Self {
        let mut changes = Self::default();
        for (path, current) in captured.iter() {
            match published.get(path) {
                None => changes.classify(path.clone(), PathChange::Added),
                Some(previous) if previous != current => {
                    changes.classify(path.clone(), PathChange::Modified);
                }
                Some(_) => {}
            }
        }
        for (path, _) in published.iter() {
            if captured.get(path).is_none() {
                changes.classify(path.clone(), PathChange::Removed);
            }
        }
        changes
    }

    /// Leaves the file out of this rebuild even if a later stat matched the old record.
    pub fn omit_rewritten(&mut self, path: ProjectPath) {
        if self.get(&path) != Some(PathChange::Removed) {
            self.0.insert(path, PathChange::Rewritten);
        }
    }

    /// Files that changed during capture.
    pub fn rewritten(&self) -> impl Iterator<Item = &ProjectPath> {
        self.paths_where(|change| change == PathChange::Rewritten)
    }

    /// Keeps only the classifications `keep` accepts.
    pub fn retain(&mut self, mut keep: impl FnMut(&ProjectPath, PathChange) -> bool) {
        self.0.retain(|path, change| keep(path, *change));
    }

    /// Records one classification a capture found, keeping the first one a path received.
    pub fn record(&mut self, path: ProjectPath, change: PathChange) {
        self.classify(path, change);
    }

    /// Records one classification, keeping the first one a path received.
    fn classify(&mut self, path: ProjectPath, change: PathChange) {
        if let Entry::Vacant(entry) = self.0.entry(path) {
            entry.insert(change);
        }
    }
}

/// Every visible file's identity key at one moment, in project-path order.
///
/// A publication records the keys an observation compares against, and a capture of the
/// visible files that an index does not hold keys each one by its stat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFileKeys<K = FileKey> {
    files: BTreeMap<ProjectPath, K>,
}

impl<K> Default for WorkspaceFileKeys<K> {
    fn default() -> Self {
        Self {
            files: BTreeMap::new(),
        }
    }
}

impl<K: Clone> WorkspaceFileKeys<K> {
    /// Collects one key set from path and key pairs.
    pub fn new(files: impl IntoIterator<Item = (ProjectPath, K)>) -> Self {
        Self {
            files: files.into_iter().collect(),
        }
    }

    pub(crate) const fn as_map(&self) -> &BTreeMap<ProjectPath, K> {
        &self.files
    }

    /// The key recorded at `path`, or nothing when no file was recorded there.
    #[must_use]
    pub fn get(&self, path: &ProjectPath) -> Option<K> {
        self.files.get(path).cloned()
    }

    /// How many files this set records.
    #[must_use]
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// Whether this set records no file at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Every recorded path with its key, in project-path order.
    pub fn iter(&self) -> impl Iterator<Item = (&ProjectPath, K)> {
        self.files
            .iter()
            .map(|(path, file_key)| (path, file_key.clone()))
    }
}

/// What one rebuild covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeSet {
    /// Only the named paths are read again; every other file is shared with the
    /// previous publication.
    Incremental(PathChanges),
    /// Every visible file is discovered and read again. Startup, watch failure, and a
    /// configuration change take this path, as does any observation that names no
    /// trustworthy path set.
    Full,
}

impl ChangeSet {
    /// Whether this rebuild replaces nothing, so the previous publication already answers
    /// for the observation that produced it.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Incremental(changes) => changes.is_empty(),
            Self::Full => false,
        }
    }
}

/// How one path's published record and its current one compare, or nothing when the
/// rebuild has no work for it.
fn classify(published: Option<FileRecord>, current: Option<FileRecord>) -> Option<PathChange> {
    match (published, current) {
        (None, Some(_)) => Some(PathChange::Added),
        (Some(_), None) => Some(PathChange::Removed),
        (Some(published), Some(current)) if published != current => Some(PathChange::Modified),
        (Some(_), Some(_)) | (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use rift_core::ProjectPath;

    use super::{ChangeSet, FileRecord, PathChange, PathChanges};
    use crate::WorkspaceIndexWarning;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn path(value: &str) -> TestResult<ProjectPath> {
        Ok(ProjectPath::new(value)?)
    }

    fn published(entries: &[(&str, u64)]) -> TestResult<BTreeMap<ProjectPath, FileRecord>> {
        entries
            .iter()
            .map(|(name, generation)| Ok((path(name)?, record(*generation))))
            .collect()
    }

    /// One explicitly selected fixture generation.
    fn record(generation: u64) -> FileRecord {
        FileRecord::Identity(
            rift_core::FileKey::released(
                "change-fixture".into(),
                generation.to_string(),
                "source".into(),
            )
            .file_state(false),
        )
    }

    fn classified(changes: &PathChanges) -> Vec<(String, PathChange)> {
        changes
            .iter()
            .map(|(path, change)| (path.as_str().to_owned(), change))
            .collect()
    }

    #[test]
    fn test_resolve_classifies_added_modified_and_removed_paths() -> TestResult {
        let published = published(&[("src/kept.rs", 8), ("src/gone.rs", 9)])?;
        let observed = vec![
            (path("src/new.rs")?, Some(record(1))),
            (path("src/kept.rs")?, Some(record(2))),
            (path("src/gone.rs")?, None),
        ];
        let resolved = PathChanges::resolve(observed, |path| published.get(path).cloned());
        assert_eq!(
            classified(&resolved),
            vec![
                ("src/gone.rs".to_owned(), PathChange::Removed),
                ("src/kept.rs".to_owned(), PathChange::Modified),
                ("src/new.rs".to_owned(), PathChange::Added),
            ]
        );
        Ok(())
    }

    #[test]
    fn test_resolve_drops_a_path_whose_bytes_did_not_change() -> TestResult {
        let published = published(&[("src/lib.rs", 3)])?;
        let observed = vec![(path("src/lib.rs")?, Some(record(3)))];
        let resolved = PathChanges::resolve(observed, |path| published.get(path).cloned());
        assert!(
            resolved.is_empty(),
            "an unchanged path leaves nothing to rebuild"
        );
        Ok(())
    }

    #[test]
    fn test_resolve_drops_a_path_absent_from_both_sides() -> TestResult {
        let observed = vec![(path("src/never.rs")?, None)];
        let resolved = PathChanges::resolve(observed, |_| None);
        assert!(resolved.is_empty(), "a path neither side holds is no work");
        Ok(())
    }

    /// A left-out file has no captured identity, and neither has a path with no file. The warning
    /// tells them apart: the same warning on both sides is no change, a left-out file gone
    /// from the disk is removed, and one left out for another reason, or readable now, is
    /// modified.
    #[test]
    fn test_resolve_tells_a_left_out_file_on_disk_from_one_gone() -> TestResult {
        let too_large = |name: &str| -> TestResult<FileRecord> {
            let project_path = path(name)?;
            let error = rift_error::errors::index::workspace_file_too_large()
                .path(std::path::Path::new(project_path.as_str()))
                .field("source.file_bytes")
                .observed(64_usize)
                .maximum(32_usize)
                .error();
            Ok(FileRecord::LeftOut(WorkspaceIndexWarning::FileTooLarge {
                path: project_path,
                error: std::sync::Arc::new(error),
            }))
        };
        let binary = |name: &str| -> TestResult<FileRecord> {
            Ok(FileRecord::LeftOut(WorkspaceIndexWarning::BinarySource(
                path(name)?,
            )))
        };
        let published: BTreeMap<ProjectPath, FileRecord> = [
            (path("kept.rs")?, too_large("kept.rs")?),
            (path("gone.rs")?, binary("gone.rs")?),
            (path("grown.rs")?, binary("grown.rs")?),
            (path("fixed.rs")?, too_large("fixed.rs")?),
        ]
        .into_iter()
        .collect();
        let observed = vec![
            (path("kept.rs")?, Some(too_large("kept.rs")?)),
            (path("gone.rs")?, None),
            (path("grown.rs")?, Some(too_large("grown.rs")?)),
            (path("fixed.rs")?, Some(record(4))),
        ];
        let resolved = PathChanges::resolve(observed, |path| published.get(path).cloned());
        assert_eq!(
            classified(&resolved),
            vec![
                ("fixed.rs".to_owned(), PathChange::Modified),
                ("gone.rs".to_owned(), PathChange::Removed),
                ("grown.rs".to_owned(), PathChange::Modified),
            ]
        );
        Ok(())
    }

    #[test]
    fn test_resolve_keeps_one_classification_per_repeated_path() -> TestResult {
        let published = published(&[("src/lib.rs", 10)])?;
        let observed = vec![
            (path("src/lib.rs")?, Some(record(5))),
            (path("src/lib.rs")?, None),
        ];
        let resolved = PathChanges::resolve(observed, |path| published.get(path).cloned());
        assert_eq!(
            classified(&resolved),
            vec![("src/lib.rs".to_owned(), PathChange::Modified)]
        );
        Ok(())
    }

    #[test]
    fn test_indexed_paths_are_the_read_half_of_every_replaced_path() -> TestResult {
        let published = published(&[("a.md", 11), ("b.md", 12)])?;
        let observed = vec![
            (path("a.md")?, Some(record(6))),
            (path("b.md")?, None),
            (path("c.md")?, Some(record(7))),
        ];
        let resolved = PathChanges::resolve(observed, |path| published.get(path).cloned());
        let changes = &resolved;
        let indexed: Vec<_> = changes.indexed().map(ProjectPath::as_str).collect();
        let replaced: Vec<_> = changes.paths().map(ProjectPath::as_str).collect();
        assert_eq!(indexed, vec!["a.md", "c.md"]);
        assert_eq!(replaced, vec!["a.md", "b.md", "c.md"]);
        assert_eq!(changes.len(), 3);
        Ok(())
    }

    #[test]
    fn test_full_is_never_empty() {
        assert!(
            !ChangeSet::Full.is_empty(),
            "a full rebuild always has work"
        );
    }
}
