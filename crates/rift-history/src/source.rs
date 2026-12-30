//! Exact Git entries for local source reads.

use std::collections::BTreeSet;

use gix::bstr::ByteSlice as _;
use gix::index::entry::{Flags, Mode};
use gix::objs::tree::EntryKind;
use rift_error::{RiftError, errors};

use crate::repository::NamedTree;
use crate::spelling::{
    FolderNames, StagedFiles, StoredEntry, WorkspaceFolder, is_listed, served_form,
};
use crate::{Repository, ResolvedRevision, TreeFile};

/// The Git state whose entries supply a source read.
#[derive(Debug, Clone)]
pub enum GitSourceState {
    /// Unconflicted stage-0 entries in the selected checkout's index.
    Index,
    /// Entries in one resolved commit, independent of later ref changes.
    Commit(ResolvedRevision),
}

/// What a selected tree or captured index holds at one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathState {
    /// A regular file.
    File,
    /// A folder with an entry below it.
    Directory,
    /// No entry at the path or below it.
    Absent,
}

/// One regular file resolved through the selected parent's recorded gitlinks.
#[derive(Debug)]
pub struct GitSourceFile {
    repository: Repository,
    file: TreeFile,
}

impl GitSourceFile {
    /// The immutable blob identity, independent of path and syntax configuration.
    #[must_use]
    pub fn blob(&self) -> rift_core::GitBlobId {
        self.file.blob()
    }

    /// Reads the selected object's original bytes under the caller's byte bound.
    ///
    /// # Errors
    /// Refuses missing objects and blobs larger than `bytes_max`.
    pub fn read_bytes(&self, bytes_max: usize) -> Result<Vec<u8>, RiftError> {
        self.repository.blob_bytes(&self.file, bytes_max)
    }
}

impl Repository {
    /// Selects one Git state through the parent's recorded submodule commits.
    ///
    /// Selection captures the index once. Each submodule uses its parent's gitlink;
    /// the initialized checkout supplies only the object store. Work is bounded by
    /// the validated submodule path's component count.
    ///
    /// # Errors
    /// Refuses invalid paths, sparse indexes, unmerged gitlinks and unavailable child repositories.
    pub fn select_source(
        self,
        state: GitSourceState,
        submodule: Option<&str>,
    ) -> Result<GitSourceSelection, RiftError> {
        let state = match state {
            GitSourceState::Index => {
                let index = self
                    .inner
                    .index()
                    .map_err(|error| storage("read source index", error))?;
                if index.is_sparse() {
                    return Err(unavailable(&self.root().display().to_string()));
                }
                SelectedState::Index(StagedFiles::new(index))
            }
            GitSourceState::Commit(revision) => SelectedState::commit(revision),
        };
        let (repository, state) = self.source_repository(state, submodule)?;
        Ok(GitSourceSelection { repository, state })
    }

    /// Selects the state `submodule` holds under `state`, following only the gitlinks
    /// `state` records, and returns the repository whose objects store it.
    ///
    /// Without `submodule` this repository and `state` are returned unchanged. Inside a
    /// submodule the selected state is always the child commit the parent records.
    ///
    /// # Errors
    /// Refuses invalid paths, unmerged gitlinks and unavailable child repositories.
    pub fn selected_state(
        self,
        state: GitSourceState,
        submodule: Option<&str>,
    ) -> Result<(Self, GitSourceState), RiftError> {
        if submodule.is_none() {
            return Ok((self, state));
        }
        let state = match state {
            GitSourceState::Index => SelectedState::Index(StagedFiles::new(
                self.inner
                    .index()
                    .map_err(|error| storage("read source index", error))?,
            )),
            GitSourceState::Commit(revision) => SelectedState::commit(revision),
        };
        let (repository, state) = self.source_repository(state, submodule)?;
        Ok((
            repository,
            match state {
                SelectedState::Index(_) => GitSourceState::Index,
                SelectedState::Commit(revision, _) => GitSourceState::Commit(revision),
            },
        ))
    }

    /// Selects the commit the child checkout at `submodule` has checked out, and returns
    /// the child repository that stores it. The child's own working files are not read.
    ///
    /// # Errors
    /// Refuses invalid paths, a path whose gitlink this checkout's index does not record,
    /// and a child whose `HEAD` names no commit.
    pub fn child_checkout(self, submodule: &str) -> Result<(Self, GitSourceState), RiftError> {
        let (repository, _) = self.selected_state(GitSourceState::Index, Some(submodule))?;
        let head = repository.resolve("HEAD")?;
        Ok((repository, GitSourceState::Commit(head)))
    }

    fn source_repository(
        mut self,
        mut state: SelectedState,
        submodule: Option<&str>,
    ) -> Result<(Self, SelectedState), RiftError> {
        let Some(submodule) = submodule else {
            return Ok((self, state));
        };
        validate_path(submodule)?;
        let mut hop = String::new();
        for component in submodule.split('/') {
            if !hop.is_empty() {
                hop.push('/');
            }
            hop.push_str(component);
            match self.source_entry(&state, &hop)?.0 {
                SourceEntry::Directory => {}
                SourceEntry::Gitlink(id) => {
                    let child = self.root().join(&hop);
                    check_directories(self.root(), &hop)?;
                    let repository = Self::open(&child)?;
                    if repository.worktree_root() != repository.root() {
                        return Err(unavailable(submodule));
                    }
                    state = SelectedState::commit(repository.resolve(&id.to_string())?);
                    self = repository;
                    hop.clear();
                }
                SourceEntry::File { .. } | SourceEntry::Missing => {
                    return Err(unavailable(submodule));
                }
            }
        }
        if !hop.is_empty() {
            return Err(unavailable(submodule));
        }
        Ok((self, state))
    }

    /// What `state` holds at `path`, beside the name Git stores it under where that is another
    /// spelling.
    fn source_entry(
        &self,
        state: &SelectedState,
        path: &str,
    ) -> Result<(SourceEntry, Option<Box<str>>), RiftError> {
        let (revision, names) = match state {
            SelectedState::Index(staged) => return staged_entry(staged, &self.workspace, path),
            SelectedState::Commit(revision, names) => (revision, names),
        };
        let tree = self.commit_tree(revision)?;
        let entry = self
            .stored_entry((&tree, names), path)
            .map_err(|error| storage("read source tree entry", error))?;
        let Some(StoredEntry {
            path: stored,
            mode,
            id,
        }) = entry
        else {
            return Ok((SourceEntry::Missing, None));
        };
        let entry = match mode.kind() {
            EntryKind::Blob | EntryKind::BlobExecutable => SourceEntry::File {
                id,
                executable: mode.is_executable(),
            },
            EntryKind::Tree => SourceEntry::Directory,
            EntryKind::Commit => SourceEntry::Gitlink(id),
            EntryKind::Link => return Err(unavailable(&self.workspace.path_of(path))),
        };
        Ok((entry, self.stored_name(path, stored.as_bytes())))
    }

    /// The names a commit serves directly in `folder`.
    fn tree_names(
        &self,
        (tree, names): NamedTree<'_, '_>,
        folder: &str,
    ) -> gix::Result<BTreeSet<String>> {
        // Files of one served folder can be stored under two spellings of it.
        let folders = if self.workspace.path_of(folder).is_ascii() {
            let entry = self.stored_entry((tree, names), folder)?;
            entry.into_iter().collect()
        } else {
            let spelled = self.workspace.names(folder, true);
            names.entries(&self.inner, tree.id, spelled)?
        };
        let mut found = BTreeSet::new();
        for folder in folders.iter().filter(|entry| entry.mode.is_tree()) {
            found.extend(names.served(&self.inner, folder.id)?);
        }
        Ok(found)
    }
}

/// [`Repository::source_entry`] in a captured index. A regular file under another spelling
/// comes before an entry of another kind at the very name, as in a listing.
fn staged_entry(
    staged: &StagedFiles,
    workspace: &WorkspaceFolder,
    path: &str,
) -> Result<(SourceEntry, Option<Box<str>>), RiftError> {
    let named = index_entry(&staged.index, &workspace.path_of(path));
    if matches!(named, Ok(SourceEntry::File { .. })) {
        return named.map(|entry| (entry, None));
    }
    let is_missing = matches!(named, Ok(SourceEntry::Missing));
    if let Some(stored) = staged.stored_path(workspace, path) {
        let found = index_entry(&staged.index, stored);
        if is_missing || matches!(found, Ok(SourceEntry::File { .. })) {
            return Ok((found?, workspace.stored_name(path, stored.as_bytes())));
        }
    }
    let folder = format!("{path}/");
    if is_missing && staged.names_below(workspace, &folder).next().is_some() {
        return Ok((SourceEntry::Directory, None));
    }
    named.map(|entry| (entry, None))
}

/// What `index` holds under the very name `path`.
fn index_entry(index: &gix::worktree::Index, path: &str) -> Result<SourceEntry, RiftError> {
    let entry = match index.entry_by_path_and_stage(
        path.as_bytes().as_bstr(),
        gix::index::entry::Stage::Unconflicted,
    ) {
        Some(entry) => entry,
        None if index
            .prefixed_entries(format!("{path}/").as_bytes().as_bstr())
            .is_some() =>
        {
            return Ok(SourceEntry::Directory);
        }
        None if index.entry_range(path.as_bytes().as_bstr()).is_some() => {
            return errors::server::read_source_conflict().path(path).fail();
        }
        None => return Ok(SourceEntry::Missing),
    };
    if entry.flags.contains(Flags::INTENT_TO_ADD) {
        return Err(unavailable(path));
    }
    Ok(match entry.mode {
        Mode::FILE | Mode::FILE_EXECUTABLE => SourceEntry::File {
            id: entry.id,
            executable: entry.mode == Mode::FILE_EXECUTABLE,
        },
        Mode::COMMIT => SourceEntry::Gitlink(entry.id),
        Mode::DIR => SourceEntry::Directory,
        _ => return Err(unavailable(path)),
    })
}

/// One repository and captured Git state, after following recorded gitlinks.
#[derive(Debug)]
pub struct GitSourceSelection {
    repository: Repository,
    state: SelectedState,
}

impl GitSourceSelection {
    /// The repository supplying this selection's entries and object store.
    #[must_use]
    pub const fn repository(&self) -> &Repository {
        &self.repository
    }

    /// The selected submodule or repository commit; absent for a captured index.
    #[must_use]
    pub fn revision(&self) -> Option<&ResolvedRevision> {
        match &self.state {
            SelectedState::Index(_) => None,
            SelectedState::Commit(revision, _) => Some(revision),
        }
    }

    /// Resolves a regular file, retaining proven absence separately from unavailability.
    ///
    /// `None` means the selected tree or captured index has no entry. Conflicts,
    /// intent-to-add entries, directories and symlinks cannot establish absence.
    ///
    /// # Errors
    /// Refuses invalid paths, unreadable entries and entries that are not regular files.
    pub fn file(self, path: &str) -> Result<Option<GitSourceFile>, RiftError> {
        Ok(self.entry(path)?.map(|file| GitSourceFile {
            repository: self.repository,
            file,
        }))
    }

    /// Reads an entry's blob identity without reading or hashing its bytes.
    ///
    /// # Errors
    /// Refuses invalid paths, unreadable entries and entries that are not regular files.
    pub fn entry(&self, path: &str) -> Result<Option<TreeFile>, RiftError> {
        validate_path(path)?;
        let (entry, stored) = self.repository.source_entry(&self.state, path)?;
        match entry {
            SourceEntry::Missing => Ok(None),
            SourceEntry::File { id, executable } => Ok(Some(TreeFile {
                path: path.to_owned(),
                stored,
                blob: id,
                executable,
            })),
            SourceEntry::Directory | SourceEntry::Gitlink(_) => Err(unavailable(path)),
        }
    }

    /// Whether the selected tree or captured index holds a regular file under the very name
    /// `stored`, whatever other spelling of it is served.
    ///
    /// # Errors
    /// Refuses an unreadable tree.
    pub fn holds(&self, stored: &str) -> Result<bool, RiftError> {
        let repository = &self.repository;
        match &self.state {
            SelectedState::Index(staged) => {
                let entry = index_entry(&staged.index, &repository.workspace.path_of(stored));
                Ok(matches!(entry, Ok(SourceEntry::File { .. })))
            }
            SelectedState::Commit(revision, names) => {
                let tree = repository.commit_tree(revision)?.id;
                let spelled = repository.workspace.names(stored, false);
                let entries = names
                    .entries(&repository.inner, tree, spelled)
                    .map_err(|error| storage("read source tree entry", error))?;
                Ok(entries.iter().any(|entry| entry.mode.is_blob()))
            }
        }
    }

    /// What the selected tree or captured index holds at `path`, whose empty spelling is
    /// the root.
    ///
    /// # Errors
    /// Refuses invalid paths, unreadable entries, symlinks, gitlinks and conflicts: none of
    /// them states a file, a folder or an absence.
    pub fn path_state(&self, path: &str) -> Result<PathState, RiftError> {
        if path.is_empty() {
            return Ok(PathState::Directory);
        }
        validate_path(path)?;
        match self.repository.source_entry(&self.state, path)?.0 {
            SourceEntry::Missing => Ok(PathState::Absent),
            SourceEntry::File { .. } => Ok(PathState::File),
            SourceEntry::Directory => Ok(PathState::Directory),
            SourceEntry::Gitlink(_) => Err(unavailable(path)),
        }
    }

    /// Names of the entries directly in `folder`, whatever each of them is: none when the
    /// selected tree or captured index holds no folder there.
    ///
    /// # Errors
    /// Refuses an invalid path and an unreadable tree.
    pub fn folder_names(&self, folder: &str) -> Result<Vec<String>, RiftError> {
        validate_path(folder)?;
        let repository = &self.repository;
        let names = match &self.state {
            SelectedState::Index(staged) => staged_names(staged, &repository.workspace, folder),
            SelectedState::Commit(revision, names) => repository
                .tree_names((&repository.commit_tree(revision)?, names), folder)
                .map_err(|error| storage("list source tree folder", error))?,
        };
        Ok(names.into_iter().collect())
    }

    /// Lists selected regular files under the same policy for index and commit states.
    ///
    /// Submodules and symlinks are excluded. Conflicts and intent-to-add entries are omitted and named
    /// by `uncovered_paths`, so callers cannot infer absence at those paths.
    ///
    /// A file whose name no project path can spell is left out.
    ///
    /// # Errors
    /// Refuses an unreadable tree.
    pub fn files(&self, includes: &dyn Fn(&str) -> bool) -> Result<Vec<TreeFile>, RiftError> {
        match &self.state {
            SelectedState::Commit(revision, _) => self.repository.tree_files(revision, includes),
            SelectedState::Index(staged) => Ok(self.index_files(&staged.index, includes)),
        }
    }

    /// Index paths whose conflict or intent-to-add state establishes no readable blob.
    #[must_use]
    pub fn uncovered_paths(&self) -> BTreeSet<String> {
        let mut paths = BTreeSet::new();
        if let SelectedState::Index(StagedFiles { index, .. }) = &self.state {
            for entry in index.entries() {
                if (entry.flags.stage() != gix::index::entry::Stage::Unconflicted
                    || entry.flags.contains(Flags::INTENT_TO_ADD))
                    && let Some(path) = self.repository.selected_name(entry.path(index), &|_| true)
                {
                    paths.insert(path.into_owned());
                }
            }
        }
        paths
    }

    fn index_files(
        &self,
        index: &gix::worktree::Index,
        includes: &dyn Fn(&str) -> bool,
    ) -> Vec<TreeFile> {
        let mut files = Vec::new();
        for entry in index.entries().iter().filter(|entry| is_listed(entry)) {
            let Some(path) = self.repository.selected_name(entry.path(index), includes) else {
                continue;
            };
            files.push(TreeFile {
                stored: self.repository.stored_name(&path, entry.path(index)),
                path: path.into_owned(),
                blob: entry.id,
                executable: entry.mode == Mode::FILE_EXECUTABLE,
            });
        }
        self.repository.keep_one_per_path(&mut files);
        files
    }
}

/// The names `staged` serves directly in `folder`.
fn staged_names(
    staged: &StagedFiles,
    workspace: &WorkspaceFolder,
    folder: &str,
) -> BTreeSet<String> {
    let stored = format!("{}/", workspace.path_of(folder));
    let entries = staged.index.prefixed_entries(stored.as_bytes().as_bstr());
    let names = entries.unwrap_or_default().iter().filter_map(|entry| {
        let below = entry.path(&staged.index).strip_prefix(stored.as_bytes())?;
        let name = std::str::from_utf8(below.split(|byte| *byte == b'/').next()?).ok()?;
        Some(served_form(name).unwrap_or_else(|| name.to_owned()))
    });
    let folder = format!("{folder}/");
    let respelled = staged.names_below(workspace, &folder).map(str::to_owned);
    names.chain(respelled).collect()
}

#[derive(Debug)]
enum SelectedState {
    Index(StagedFiles),
    /// A commit, and the names read in its folders so far.
    Commit(ResolvedRevision, FolderNames),
}

impl SelectedState {
    fn commit(revision: ResolvedRevision) -> Self {
        Self::Commit(revision, FolderNames::default())
    }
}

enum SourceEntry {
    Missing,
    File { id: gix::ObjectId, executable: bool },
    Directory,
    Gitlink(gix::ObjectId),
}

fn validate_path(path: &str) -> Result<(), RiftError> {
    rift_core::SourcePath::new(path)?;
    if path.split('/').any(str::is_empty) {
        return Err(unavailable(path));
    }
    Ok(())
}

fn check_directories(root: &std::path::Path, path: &str) -> Result<(), RiftError> {
    let mut child = root.to_path_buf();
    for component in path.split('/') {
        child.push(component);
        let metadata = std::fs::symlink_metadata(&child)
            .map_err(|error| storage("read submodule directory", error))?;
        if !metadata.is_dir() {
            return Err(unavailable(path));
        }
    }
    Ok(())
}

/// Checks that a saved submodule selector names an initialized child checkout.
///
/// # Errors
/// Refuses symlinks, missing directories and paths resolved into the parent repository.
pub fn validate_saved_submodule(root: &std::path::Path, submodule: &str) -> Result<(), RiftError> {
    // Each directory prefix may be an ordinary directory or an initialized child checkout.
    // At least the final prefix must be a child, rather than discovery finding its parent.
    let mut child = root.to_path_buf();
    for component in submodule.split('/') {
        child.push(component);
        let metadata = std::fs::symlink_metadata(&child).map_err(|error| {
            errors::server::read_storage()
                .operation("read child checkout")
                .path(submodule)
                .io(error)
                .error()
        })?;
        if !metadata.is_dir() {
            return errors::server::read_source_unavailable()
                .path(submodule)
                .fail();
        }
    }
    let repository = Repository::open(&child)?;
    if repository.worktree_root() != repository.root() {
        return errors::server::read_source_unavailable()
            .path(submodule)
            .fail();
    }
    Ok(())
}

fn unavailable(path: &str) -> RiftError {
    errors::server::read_source_unavailable().path(path).error()
}

fn storage(operation: &str, error: impl std::fmt::Display) -> RiftError {
    errors::history::storage()
        .operation(operation)
        .detail(error)
        .error()
}

#[cfg(test)]
mod tests {
    use super::{GitSourceState, PathState, Repository};
    use crate::fixture::{self, commit_all, git, init, merge_conflict};
    use rift_error::errors;
    use std::fs;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// A wrong trailing checksum changes no read, since none hashes the index file.
    #[test]
    fn an_index_is_read_without_its_checksum() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        fs::write(root.path().join("file"), "committed")?;
        commit_all(root.path(), "initial");
        let index = root.path().join(".git/index");
        let mut bytes = fs::read(&index)?;
        let last = bytes.last_mut().expect("an index file has bytes");
        *last ^= 0xff;
        fs::write(&index, bytes)?;
        let repository = Repository::open(root.path())?;
        assert!(repository.working_tree_changes()?.is_empty());
        let file = repository
            .select_source(GitSourceState::Index, None)?
            .file("file")?
            .expect("staged file");
        assert_eq!(file.read_bytes(100)?, b"committed");
        Ok(())
    }

    /// A commit and the index state files, folders and absences, whatever the disk holds.
    #[test]
    fn a_selection_states_what_it_holds_at_a_path() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        fs::create_dir_all(root.path().join("lib/inner"))?;
        fs::write(root.path().join("lib/inner/file"), "committed")?;
        commit_all(root.path(), "initial");
        fs::write(root.path().join("lib/late"), "saved")?;
        let head = Repository::open(root.path())?.resolve("HEAD")?;
        for state in [GitSourceState::Commit(head), GitSourceState::Index] {
            let selected = Repository::open(root.path())?.select_source(state, None)?;
            for (path, expected) in [
                ("", PathState::Directory),
                ("lib", PathState::Directory),
                ("lib/inner/file", PathState::File),
                ("lib/late", PathState::Absent),
                ("gone/file", PathState::Absent),
            ] {
                assert_eq!(selected.path_state(path)?, expected, "{path}");
            }
            assert!(selected.path_state("lib//inner").is_err());
        }
        Ok(())
    }

    /// A symbolic link is no regular file: it hides none that is stored under another spelling
    /// of its name.
    #[test]
    fn a_file_is_found_beside_a_link_stored_under_another_spelling() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        crate::fixture::commit_raw_paths_and_link(
            root.path(),
            &[("cafe\u{301}.rs".as_bytes(), "text")],
            "caf\u{e9}.rs".as_bytes(),
            "refs/heads/raw",
        );
        git(root.path(), &["read-tree", "refs/heads/raw"]);
        let revision = Repository::open(root.path())?.resolve("raw")?;
        for state in [GitSourceState::Index, GitSourceState::Commit(revision)] {
            let selected = Repository::open(root.path())?.select_source(state, None)?;
            let files = selected.files(&|_| true)?;
            assert_eq!(files.len(), 1, "{files:?}");
            assert_eq!(files[0].path(), "caf\u{e9}.rs");
            assert_eq!(files[0].stored_path(), "cafe\u{301}.rs");
            assert_eq!(selected.entry("caf\u{e9}.rs")?.as_ref(), Some(&files[0]));
        }
        Ok(())
    }

    /// The names in a folder come from the commit or the index, below the workspace.
    #[test]
    fn a_selection_names_the_entries_of_a_folder() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        for workspace in ["", "part"] {
            let tests = root.path().join(workspace).join("tests");
            fs::create_dir_all(tests.join("common"))?;
            for file in ["common/mod.rs", "common/more.rs", "it.rs"] {
                fs::write(tests.join(file), "committed")?;
            }
        }
        commit_all(root.path(), "initial");
        for workspace in ["", "part"] {
            let workspace = root.path().join(workspace);
            fs::write(workspace.join("tests/late.rs"), "saved")?;
            let head = Repository::open(&workspace)?.resolve("HEAD")?;
            for state in [GitSourceState::Commit(head), GitSourceState::Index] {
                let selected = Repository::open(&workspace)?.select_source(state, None)?;
                assert_eq!(selected.folder_names("tests")?, ["common", "it.rs"]);
                for folder in ["benches", "tests/it.rs"] {
                    assert!(selected.folder_names(folder)?.is_empty(), "{folder}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn selected_index_retains_its_entry_after_staging_moves() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        fs::write(root.path().join("file"), "committed")?;
        commit_all(root.path(), "initial");
        let selected = Repository::open(root.path())?.select_source(GitSourceState::Index, None)?;
        fs::write(root.path().join("file"), "staged")?;
        git(root.path(), &["add", "file"]);
        let held = selected.file("file")?.expect("captured file");
        let current = Repository::open(root.path())?
            .select_source(GitSourceState::Index, None)?
            .file("file")?
            .expect("current file");
        assert_eq!(held.read_bytes(100)?, b"committed");
        assert_eq!(current.read_bytes(100)?, b"staged");
        assert_ne!(held.blob(), current.blob());
        Ok(())
    }

    #[test]
    fn selected_states_distinguish_absence_from_nonregular_entries() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        fs::create_dir(root.path().join("directory"))?;
        fs::write(root.path().join("directory/file"), "source")?;
        commit_all(root.path(), "initial");
        let repository = Repository::open(root.path())?;
        let revision = repository.resolve("HEAD")?;
        for state in [GitSourceState::Index, GitSourceState::Commit(revision)] {
            let selection = Repository::open(root.path())?.select_source(state.clone(), None)?;
            assert!(selection.file("missing")?.is_none());
            let selection = Repository::open(root.path())?.select_source(state.clone(), None)?;
            assert!(selection.file("directory").is_err());
            let selection = Repository::open(root.path())?.select_source(state, None)?;
            assert!(selection.file("directory/file")?.is_some());
        }
        Ok(())
    }

    #[test]
    fn staged_names_no_project_path_spells_are_left_out() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        crate::fixture::commit_raw_paths(
            root.path(),
            &[
                (b"tab\there.rs", ""),
                (b"evil-\xff.rs", ""),
                (b"kept.rs", ""),
            ],
            "refs/heads/raw",
        );
        // Git for Windows checks even index-only names for control characters.
        git(
            root.path(),
            &[
                "-c",
                "core.protectNTFS=false",
                "read-tree",
                "refs/heads/raw",
            ],
        );
        let staged = Repository::open(root.path())?.select_source(GitSourceState::Index, None)?;
        let files = staged.files(&|_| true)?;
        let files: Vec<_> = files.iter().map(crate::TreeFile::path).collect();
        assert_eq!(files, ["kept.rs"]);
        assert!(staged.uncovered_paths().is_empty());
        Ok(())
    }

    #[test]
    fn index_and_commit_find_the_files_of_a_folder_stored_under_two_spellings() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        let (composed, decomposed) = ("caf\u{e9}", "cafe\u{301}");
        crate::fixture::commit_raw_folders(
            root.path(),
            &[
                (decomposed.as_bytes(), &[("u\u{308}.rs".as_bytes(), "1")]),
                (
                    composed.as_bytes(),
                    // The Kelvin sign is no spelling of the letter K.
                    &[(b"plain.rs", "2"), ("\u{212a}.rs".as_bytes(), "3")],
                ),
            ],
            "refs/heads/raw",
        );
        git(root.path(), &["read-tree", "refs/heads/raw"]);
        let revision = Repository::open(root.path())?.resolve("raw")?;
        for state in [GitSourceState::Index, GitSourceState::Commit(revision)] {
            let selected = Repository::open(root.path())?.select_source(state, None)?;
            let files = selected.files(&|_| true)?;
            let paths: Vec<_> = files.iter().map(crate::TreeFile::path).collect();
            assert_eq!(paths, ["caf\u{e9}/plain.rs", "caf\u{e9}/\u{fc}.rs"]);
            for file in &files {
                assert_eq!(selected.entry(file.path())?.as_ref(), Some(file));
                assert_eq!(selected.path_state(file.path())?, PathState::File);
            }
            assert_eq!(files[1].stored_path(), "cafe\u{301}/u\u{308}.rs");
            assert_eq!(selected.path_state(composed)?, PathState::Directory);
            assert_eq!(selected.path_state("caf\u{e9}/no.rs")?, PathState::Absent);
            assert_eq!(
                selected.folder_names(composed)?,
                ["plain.rs", "\u{fc}.rs", "\u{212a}.rs"]
            );
        }
        Ok(())
    }

    #[test]
    fn index_and_commit_inventories_share_identity_filtering() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        fs::write(root.path().join("before.rs"), "pub fn beacon() {}")?;
        fs::write(root.path().join("other.rs"), "pub fn other() {}")?;
        commit_all(root.path(), "initial");
        let repository = Repository::open(root.path())?;
        let revision = repository.resolve("HEAD")?;
        let committed = repository.select_source(GitSourceState::Commit(revision), None)?;
        let original = committed.entry("before.rs")?.expect("original entry");
        git(root.path(), &["mv", "before.rs", "after.rs"]);
        let cached = Repository::open(root.path())?.select_source(GitSourceState::Index, None)?;
        let renamed = cached.entry("after.rs")?.expect("renamed entry");
        assert_eq!(original.blob(), renamed.blob());
        assert_ne!(original.path(), renamed.path());
        assert!(cached.entry("before.rs")?.is_none());
        assert_eq!(committed.files(&|_| true)?.len(), 2);
        assert_eq!(cached.files(&|_| true)?.len(), 2);
        for selection in [&committed, &cached] {
            assert_eq!(selection.files(&|path| path == "other.rs")?.len(), 1);
            assert_eq!(selection.files(&|_| true)?.len(), 2);
            assert!(selection.files(&|_| false)?.is_empty());
        }
        assert!(committed.revision().is_some());
        assert!(cached.revision().is_none());
        assert_eq!(cached.repository().root(), root.path().canonicalize()?);
        Ok(())
    }

    #[test]
    fn sparse_index_cannot_establish_absence_for_excluded_directories() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        for path in ["included", "excluded"] {
            fs::create_dir(root.path().join(path))?;
            fs::write(root.path().join(path).join("file"), path)?;
        }
        commit_all(root.path(), "initial");
        git(
            root.path(),
            &["sparse-checkout", "init", "--cone", "--sparse-index"],
        );
        git(root.path(), &["sparse-checkout", "set", "included"]);
        let repository = Repository::open(root.path())?;
        let revision = repository.resolve("HEAD")?;
        assert!(
            repository
                .select_source(GitSourceState::Index, None)
                .is_err()
        );
        let committed =
            Repository::open(root.path())?.select_source(GitSourceState::Commit(revision), None)?;
        assert!(committed.entry("excluded/file")?.is_some());
        Ok(())
    }

    #[test]
    fn conflict_without_ours_is_unavailable_instead_of_absent() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        fs::write(root.path().join("file"), "base")?;
        commit_all(root.path(), "initial");
        git(root.path(), &["checkout", "-b", "other"]);
        fs::write(root.path().join("file"), "theirs")?;
        commit_all(root.path(), "edit");
        git(root.path(), &["checkout", "main"]);
        git(root.path(), &["rm", "file"]);
        commit_all(root.path(), "remove");
        merge_conflict(root.path(), "other");
        let selection =
            Repository::open(root.path())?.select_source(GitSourceState::Index, None)?;
        assert_eq!(
            selection.uncovered_paths().into_iter().collect::<Vec<_>>(),
            ["file"]
        );
        assert!(selection.files(&|_| true)?.is_empty());
        let refused = selection.file("file").expect_err("a file in conflict");
        assert_eq!(refused.slug(), errors::server::read_source_conflict::SLUG);
        Ok(())
    }

    #[test]
    fn index_files_list_every_unconflicted_blob() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fixture::init(root);
        fs::write(root.join("committed.rs"), "pub fn committed() {}\n").expect("committed");
        fixture::commit_all(root, "initial");
        fs::write(root.join("staged.rs"), "pub fn staged() {}\n").expect("staged");
        fs::write(root.join("intended.rs"), "pub fn intended() {}\n").expect("intended");
        fs::write(root.join("untracked.rs"), "pub fn untracked() {}\n").expect("untracked");
        fixture::git(root, &["add", "staged.rs"]);
        fixture::git(root, &["add", "--intent-to-add", "intended.rs"]);
        let selected = Repository::open(root)
            .expect("repository")
            .select_source(GitSourceState::Index, None)
            .expect("index selection");
        let files = selected
            .files(&|path| path != "committed.rs")
            .expect("index files");
        assert_eq!(
            files.iter().map(crate::TreeFile::path).collect::<Vec<_>>(),
            ["staged.rs"]
        );
        let all = selected.files(&|_| true).expect("all index files");
        assert_eq!(
            all.iter().map(crate::TreeFile::path).collect::<Vec<_>>(),
            ["committed.rs", "staged.rs"]
        );
        let staged = selected
            .file("staged.rs")
            .expect("staged entry")
            .expect("staged file")
            .read_bytes(1024)
            .expect("staged blob");
        assert_eq!(staged, b"pub fn staged() {}\n");
    }

    #[test]
    fn a_child_checkout_selects_its_head_and_refuses_an_unrecorded_repository() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fixture::init(root);
        fs::create_dir_all(root.join("plain")).expect("plain directory");
        fs::write(root.join("plain/file.rs"), "pub fn plain() {}\n").expect("plain file");
        for name in ["child", "stray"] {
            let child = root.join(name);
            fs::create_dir_all(&child).expect("child directory");
            fixture::init(&child);
            fs::write(child.join("lib.rs"), "pub fn child() {}\n").expect("child file");
            fixture::commit_all(&child, "child");
        }
        fixture::git(root, &["add", "plain", "child"]);
        fixture::git(root, &["commit", "-q", "-m", "record child"]);
        let (repository, state) = Repository::open(root)
            .expect("repository")
            .child_checkout("child")
            .expect("child checkout");
        assert!(repository.root().ends_with("child"));
        let files = repository
            .select_source(state, None)
            .expect("child selection")
            .files(&|_| true)
            .expect("child files");
        assert_eq!(
            files.iter().map(crate::TreeFile::path).collect::<Vec<_>>(),
            ["lib.rs"]
        );
        for path in ["stray", "plain", "absent", "plain/file.rs"] {
            assert!(
                Repository::open(root)
                    .expect("repository")
                    .child_checkout(path)
                    .is_err(),
                "{path} is no recorded child checkout"
            );
        }
    }
}
