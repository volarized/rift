//! Exact Git entries for local source reads.

use std::collections::BTreeSet;

use gix::bstr::ByteSlice as _;
use gix::index::entry::{Flags, Mode, Stage};
use gix::objs::tree::EntryKind;
use rift_error::{RiftError, errors};

use crate::repository::NamedTree;
use crate::spelling::{
    FolderNames, StagedFiles, StoredEntry, WorkspaceFolder, is_listed, served_form,
};
use crate::{GitIndexSnapshot, RecordedSubmodules, Repository, ResolvedRevision, TreeFile};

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
    fn staged_files(&self) -> Result<StagedFiles, RiftError> {
        self.inner
            .index_or_empty()
            .map(StagedFiles::new)
            .map_err(|error| storage("read source index", error))
    }

    /// Read just the components below the matching sparse directory. The stored
    /// path includes the prefix so stopped gitlinks use the same depth as commits.
    fn sparse_entry(
        &self,
        staged: &StagedFiles,
        path: &str,
        respell: bool,
    ) -> Result<Option<StoredEntry>, RiftError> {
        let full = self.workspace.path_of(path);
        let Some((entry, start)) = crate::git_index::sparse_parent(&staged.index, &full) else {
            return Ok(None);
        };
        let suffix = &full[start..];
        let mut found = if suffix.is_ascii() || !respell {
            let tree = self
                .inner
                .find_tree(entry.id)
                .map_err(|e| storage("read sparse tree", e))?;
            crate::repository::entry_named(&tree, suffix)
                .map_err(|e| storage("read sparse entry", e))?
        } else {
            let entries = FolderNames::default()
                .walk(
                    &self.inner,
                    entry.id,
                    suffix.split('/').map(|name| (name, true)),
                )
                .map_err(|e| storage("read sparse entry", e))?;
            let deepest = entries
                .iter()
                .map(|e| e.path.split('/').count())
                .max()
                .unwrap_or_default();
            crate::spelling::served_one(
                entries
                    .into_iter()
                    .filter(|e| e.path.split('/').count() == deepest)
                    .collect(),
                suffix,
            )
        };
        if let Some(found) = &mut found {
            found.path.insert_str(0, &full[..start]);
        }
        Ok(found)
    }

    /// Selects one Git state through the parent's recorded submodule commits.
    ///
    /// Selection captures the index once. Each submodule uses its parent's gitlink;
    /// the checkout or retained module repository supplies only the object store. Work is
    /// bounded by the validated submodule path's component count.
    ///
    /// # Errors
    /// Refuses invalid paths, unreadable sparse trees, unmerged gitlinks and unavailable children.
    pub fn select_source(
        self,
        state: GitSourceState,
        submodule: Option<&str>,
    ) -> Result<GitSourceSelection, RiftError> {
        let state = match state {
            GitSourceState::Index => SelectedState::Index(self.staged_files()?),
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
            GitSourceState::Index => SelectedState::Index(self.staged_files()?),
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
            let (entry, stored) = self.source_entry(&state, &hop)?;
            match entry {
                SourceEntry::Directory => {}
                SourceEntry::Gitlink(id) => {
                    let folder = stored.as_deref().unwrap_or(&hop);
                    let repository = self.recorded_child(folder)?;
                    state = SelectedState::commit(repository.resolve(&id.to_string())?);
                    self = repository;
                    hop.clear();
                }
                SourceEntry::File { .. }
                | SourceEntry::Missing
                | SourceEntry::Link
                | SourceEntry::BelowGitlink(_, _) => {
                    return Err(unavailable(submodule));
                }
            }
        }
        if !hop.is_empty() {
            return Err(unavailable(submodule));
        }
        Ok((self, state))
    }

    /// Opens the stored child folder, or its retained object store after removal.
    fn recorded_child(&self, folder: &str) -> Result<Self, RiftError> {
        let root = self.root().join(folder);
        if root.exists() {
            check_directories(self.root(), folder)?;
            if let Ok(repository) = Self::open(&root)
                && repository.worktree_root() == repository.root()
            {
                return Ok(repository);
            }
        }
        self.retained_submodule(folder)
    }

    /// What `state` holds at `path`, beside the name Git stores it under where that is another
    /// spelling.
    fn source_entry(
        &self,
        state: &SelectedState,
        path: &str,
    ) -> Result<(SourceEntry, Option<Box<str>>), RiftError> {
        let entry = match state {
            SelectedState::Index(staged)
                if crate::git_index::sparse_parent(
                    &staged.index,
                    &self.workspace.path_of(path),
                )
                .is_some() =>
            {
                self.sparse_entry(staged, path, true)?
            }
            SelectedState::Index(staged) => {
                for (end, _) in path.match_indices('/') {
                    let found = staged_entry(staged, &self.workspace, &path[..end])?;
                    match found.0 {
                        SourceEntry::Directory => {}
                        SourceEntry::Gitlink(_) => {
                            return Ok((
                                SourceEntry::BelowGitlink(
                                    path[..end].into(),
                                    path[end + 1..].into(),
                                ),
                                found.1,
                            ));
                        }
                        _ => return Ok((SourceEntry::Missing, None)),
                    }
                }
                return staged_entry(staged, &self.workspace, path);
            }
            SelectedState::Commit(revision, names) => {
                let tree = self.commit_tree(revision)?;
                self.walk_entry((&tree, names), path)
                    .map_err(|error| storage("read source tree entry", error))?
            }
        };
        let Some(StoredEntry {
            path: stored,
            mode,
            id,
        }) = entry
        else {
            return Ok((SourceEntry::Missing, None));
        };
        let depth = self.workspace.path_of(path).split('/').count();
        let stopped = stored.split('/').count();
        if stopped < depth {
            let workspace_depth = depth - path.split('/').count();
            if stopped <= workspace_depth {
                return Ok((SourceEntry::Missing, None));
            }
            if mode.is_commit() {
                let components = path.split('/').count() - (depth - stopped);
                let end = path
                    .match_indices('/')
                    .nth(components - 1)
                    .map(|(end, _)| end)
                    .expect("a stopped entry has a suffix");
                return Ok((
                    SourceEntry::BelowGitlink(path[..end].into(), path[end + 1..].into()),
                    self.stored_name(&path[..end], stored.as_bytes()),
                ));
            }
            return Ok((SourceEntry::Missing, None));
        }
        let entry = match mode.kind() {
            EntryKind::Blob | EntryKind::BlobExecutable => SourceEntry::File {
                id,
                executable: mode.is_executable(),
            },
            EntryKind::Tree => SourceEntry::Directory,
            EntryKind::Commit => SourceEntry::Gitlink(id),
            EntryKind::Link => SourceEntry::Link,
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
            return errors::server::read_source_conflict()
                .path(rift_core::excerpt(path))
                .fail();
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
        Mode::SYMLINK => SourceEntry::Link,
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

    /// Resolves a regular file through recorded gitlinks, retaining proven absence separately
    /// from unavailability.
    ///
    /// `None` means the selected tree or captured index has no entry. Conflicts,
    /// intent-to-add entries, directories and symlinks cannot establish absence.
    ///
    /// # Errors
    /// Refuses invalid paths, unreadable entries and entries that are not regular files.
    pub fn file(self, path: &str) -> Result<Option<GitSourceFile>, RiftError> {
        validate_path(path)?;
        let mut selected = self;
        let mut below = path;
        let mut owned;
        while let SourceEntry::BelowGitlink(folder, inside) =
            selected.repository.source_entry(&selected.state, below)?.0
        {
            let (repository, state) = selected
                .repository
                .source_repository(selected.state, Some(&folder))?;
            selected = Self { repository, state };
            owned = inside;
            below = &owned;
        }
        Ok(selected.entry(below)?.map(|file| GitSourceFile {
            repository: selected.repository,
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
            SourceEntry::Directory
            | SourceEntry::Gitlink(_)
            | SourceEntry::BelowGitlink(_, _)
            | SourceEntry::Link => Err(unavailable(path)),
        }
    }

    /// Whether this state establishes a file or its absence, including below a link.
    #[must_use]
    pub fn covers(&self, path: &str) -> bool {
        validate_path(path).is_ok()
            && self
                .repository
                .source_entry(&self.state, path)
                .is_ok_and(|(entry, _)| !matches!(entry, SourceEntry::Link))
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
                if let Some(entry) = repository.sparse_entry(staged, stored, false)? {
                    return Ok(
                        entry.mode.is_blob() && entry.path == repository.workspace.path_of(stored)
                    );
                }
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
        self.selected_path_state(path, false)
    }

    /// The entry visible to a package in this tree. A recorded submodule
    /// occupies a folder, but its checkout contributes no package files.
    ///
    /// # Errors
    /// Refuses invalid paths, unreadable entries, symlinks and conflicts.
    pub fn package_path_state(&self, path: &str) -> Result<PathState, RiftError> {
        self.selected_path_state(path, true)
    }

    fn selected_path_state(&self, path: &str, package: bool) -> Result<PathState, RiftError> {
        if path.is_empty() {
            return Ok(PathState::Directory);
        }
        validate_path(path)?;
        match self.repository.source_entry(&self.state, path)?.0 {
            SourceEntry::Missing => Ok(PathState::Absent),
            SourceEntry::File { .. } => Ok(PathState::File),
            SourceEntry::Directory => Ok(PathState::Directory),
            SourceEntry::Gitlink(_) if package => Ok(PathState::Directory),
            SourceEntry::BelowGitlink(_, _) if package => Ok(PathState::Absent),
            SourceEntry::Gitlink(_) | SourceEntry::BelowGitlink(_, _) | SourceEntry::Link => {
                Err(unavailable(path))
            }
        }
    }

    /// Names of the entries directly in `folder`, whatever each of them is: none when the
    /// selected tree or captured index holds no folder there.
    ///
    /// # Errors
    /// Refuses an invalid path and an unreadable tree.
    pub fn folder_names(&self, folder: &str) -> Result<Vec<String>, RiftError> {
        validate_path(folder)?;
        if !matches!(
            self.repository.source_entry(&self.state, folder)?.0,
            SourceEntry::Directory
        ) {
            return Ok(Vec::new());
        }
        let repository = &self.repository;
        let names = match &self.state {
            SelectedState::Index(staged) => {
                let prefix = format!("{}/", repository.workspace.path_of(folder));
                let tree = match crate::git_index::sparse_parent(&staged.index, &prefix) {
                    Some((entry, start)) if start == prefix.len() => Some(entry.id),
                    Some(_) => repository.sparse_entry(staged, folder, true)?.map(|e| e.id),
                    None => None,
                };
                if let Some(tree) = tree {
                    FolderNames::default()
                        .served(&repository.inner, tree)
                        .map_err(|e| storage("list sparse folder", e))?
                        .into_iter()
                        .collect()
                } else {
                    staged_names(staged, &repository.workspace, folder)
                }
            }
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
            SelectedState::Index(staged) => self
                .index_files(&staged.index, includes, false, &|_| Ok(()))
                .map(|(files, _)| files),
        }
    }

    /// The files of [`Self::files`] and the recorded submodules, from one walk of the tree.
    ///
    /// # Errors
    /// Refuses an unreadable tree.
    pub fn inventory(
        &self,
        includes: &dyn Fn(&str) -> bool,
    ) -> Result<(Vec<TreeFile>, RecordedSubmodules), RiftError> {
        self.inventory_with(includes, &|_| Ok(()))
    }

    /// Lists selected files, checking the comparison and reserving space for
    /// sparse index entries as the walk reaches them. Zero bytes checks cancellation.
    ///
    /// # Errors
    /// Returns tree read failures and refusals from the caller.
    pub fn inventory_with(
        &self,
        includes: &dyn Fn(&str) -> bool,
        charge: &dyn Fn(usize) -> Result<(), RiftError>,
    ) -> Result<(Vec<TreeFile>, RecordedSubmodules), RiftError> {
        match &self.state {
            SelectedState::Commit(revision, _) => {
                self.repository.tree_inventory(revision, includes, charge)
            }
            SelectedState::Index(staged) => {
                self.index_files(&staged.index, includes, false, charge)
            }
        }
    }

    /// Lists recorded submodules, keeping the same stored spelling as a lookup.
    ///
    /// # Errors
    /// Refuses an unreadable commit tree.
    pub fn submodules(&self) -> Result<Vec<TreeFile>, RiftError> {
        let listed = match &self.state {
            SelectedState::Commit(revision, _) => {
                self.repository.tree_entries(revision, &|_| true, true)?
            }
            SelectedState::Index(staged) => {
                self.index_files(&staged.index, &|_| true, true, &|_| Ok(()))?
                    .0
            }
        };
        let mut kept = Vec::new();
        for file in listed {
            let (entry, stored) = self.repository.source_entry(&self.state, file.path())?;
            if matches!(entry, SourceEntry::Gitlink(id) if id == file.blob)
                && stored.as_deref().unwrap_or(file.path()) == file.stored_path()
            {
                kept.push(file);
            }
        }
        Ok(kept)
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
        gitlinks: bool,
        charge: &dyn Fn(usize) -> Result<(), RiftError>,
    ) -> Result<(Vec<TreeFile>, RecordedSubmodules), RiftError> {
        let mut files = Vec::new();
        let mut recorded = RecordedSubmodules::new();
        let mut visit = |raw: &[u8], id, link: bool, executable: bool| -> Result<(), RiftError> {
            if link && let Some((path, commit)) = self.repository.recorded_submodule(raw, id) {
                if index.is_sparse() {
                    charge(256 + path.len())?;
                }
                recorded.insert(path, commit);
            }
            if link == gitlinks
                && let Some(path) = self.repository.selected_name(raw, includes)
            {
                // Vector growth and sorting, plus the two maps of file and identity
                // the comparison keeps, each holding an owned path.
                if index.is_sparse() {
                    charge(
                        512usize
                            .saturating_add(path.len().saturating_mul(4))
                            .saturating_add(raw.len()),
                    )?;
                }
                files.push(TreeFile {
                    stored: self.repository.stored_name(&path, raw),
                    path: path.into_owned(),
                    blob: id,
                    executable,
                });
            }
            Ok(())
        };
        for entry in index.entries() {
            charge(0)?;
            let raw = entry.path(index);
            if is_listed(entry) || is_gitlink(entry) {
                visit(
                    raw,
                    entry.id,
                    is_gitlink(entry),
                    entry.mode == Mode::FILE_EXECUTABLE,
                )?;
            } else if entry.mode.is_sparse()
                && entry.flags.stage() == Stage::Unconflicted
                && !entry.flags.contains(Flags::INTENT_TO_ADD)
            {
                let mut pending = vec![(raw.to_vec(), entry.id)];
                while let Some((prefix, tree)) = pending.pop() {
                    charge(0)?;
                    let tree = self
                        .repository
                        .inner
                        .find_tree(tree)
                        .map_err(|e| storage("read sparse tree", e))?;
                    for child in tree.iter() {
                        charge(0)?;
                        let child = child.map_err(|e| storage("walk sparse tree", e))?;
                        let mut path = prefix.clone();
                        path.extend_from_slice(child.filename());
                        let mode = child.mode();
                        if mode.is_tree() {
                            charge(128 + path.len())?;
                            path.push(b'/');
                            pending.push((path, child.object_id()));
                        } else if mode.is_blob() || mode.is_commit() {
                            visit(
                                &path,
                                child.object_id(),
                                mode.is_commit(),
                                mode.is_executable(),
                            )?;
                        }
                    }
                }
            }
        }
        self.repository.keep_one_per_path(&mut files);
        Ok((files, recorded))
    }
}

impl Repository {
    /// The submodules of the checkout whose captured index is `snapshot`, also those with a
    /// conflict: such a one has the commit of the branch that is checked out, if it records one.
    /// An index file that cannot be read leaves the submodules of `HEAD`.
    #[must_use]
    pub fn live_submodules(&self, snapshot: Option<&GitIndexSnapshot>) -> RecordedSubmodules {
        let Some(snapshot) = snapshot else {
            return self.submodules_without_index();
        };
        let mut submodules = RecordedSubmodules::new();
        for entry in snapshot.index.entries() {
            if entry.mode != Mode::COMMIT || entry.flags.contains(Flags::INTENT_TO_ADD) {
                continue;
            }
            let recorded = self.recorded_submodule(entry.path(&snapshot.index), entry.id);
            if let Some((path, commit)) = recorded
                && (entry.flags.stage() == Stage::Ours || !submodules.contains_key(&path))
            {
                submodules.insert(path, commit);
            }
        }
        submodules
    }

    /// Whether `accepts` takes the path of a file in the index of this repository; none when
    /// the index cannot be read. The first such path ends it, and no file is read.
    #[must_use]
    pub fn stages_file(&self, accepts: &dyn Fn(&str) -> bool) -> Option<bool> {
        let index = self.inner.index_or_empty().ok()?;
        let files = index
            .entries()
            .iter()
            .filter(|entry| entry.mode != Mode::COMMIT);
        Some(
            files
                .filter_map(|entry| std::str::from_utf8(entry.path(&index)).ok())
                .any(accepts),
        )
    }
}

/// Whether `entry` records the commit of a submodule, without a conflict.
fn is_gitlink(entry: &gix::index::Entry) -> bool {
    entry.mode == Mode::COMMIT
        && entry.flags.stage() == Stage::Unconflicted
        && !entry.flags.contains(Flags::INTENT_TO_ADD)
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
    BelowGitlink(String, String),
    Link,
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
                .path(rift_core::excerpt(submodule))
                .io(error)
                .error()
        })?;
        if !metadata.is_dir() {
            return errors::server::read_source_unavailable()
                .path(rift_core::excerpt(submodule))
                .fail();
        }
    }
    let repository = Repository::open(&child)?;
    if repository.worktree_root() != repository.root() {
        return errors::server::read_source_unavailable()
            .path(rift_core::excerpt(submodule))
            .fail();
    }
    Ok(())
}

/// Whether `path` is a folder below `root` that no link leads to, as a submodule is: Git takes
/// one that is missing for deleted, and a file or link in its place for another thing. A part
/// that cannot be looked at counts as a folder.
#[must_use]
pub fn is_saved_folder(root: &std::path::Path, path: &str) -> bool {
    use std::io::ErrorKind::{NotADirectory, NotFound};

    let mut folder = root.to_path_buf();
    path.split('/').all(|name| {
        folder.push(name);
        match std::fs::symlink_metadata(&folder) {
            Ok(metadata) => metadata.is_dir(),
            Err(error) => !matches!(error.kind(), NotFound | NotADirectory),
        }
    })
}

/// The repository checked out at the submodule `path` below `root`, and none where nothing is
/// checked out. The log names no failure: the rules of the workspace can hide the submodule.
///
/// # Errors
/// Refuses a checkout whose repository cannot be opened.
pub fn saved_submodule(
    root: &std::path::Path,
    path: &str,
) -> Result<Option<Repository>, RiftError> {
    let folder = root.join(path);
    if !is_saved_folder(root, path)
        || std::fs::symlink_metadata(folder.join(gix::discover::DOT_GIT_DIR)).is_err()
    {
        return Ok(None);
    }
    let repository = Repository::open_noting(&folder, |_, _| ())?;
    // One that is broken lets the discovery go on to the repository around it.
    if repository.worktree_root() != repository.root() {
        return Err(unavailable(path));
    }
    Ok(Some(repository))
}

fn unavailable(path: &str) -> RiftError {
    errors::server::read_source_unavailable()
        .path(rift_core::excerpt(path))
        .error()
}

fn storage(operation: &str, error: impl std::fmt::Display) -> RiftError {
    errors::history::storage()
        .operation(operation)
        .detail(error)
        .error()
}

#[cfg(test)]
mod tests {
    use super::{GitSourceState, PathState, Repository, is_saved_folder, saved_submodule};
    use crate::fixture::{self, commit_all, git, init, merge_conflict};
    use rift_error::errors;
    use std::fs;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    /// Repeating a coverage check must reuse the buffers of the same two trees.
    #[test]
    fn comparison_memory_reuses_tree_buffers() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        fs::create_dir(root.path().join("src"))?;
        for i in 0..128 {
            fs::write(root.path().join(format!("entry_{i}")), "")?;
        }
        let retained = |count: usize| -> TestResult<usize> {
            use std::fmt::Write as _;

            let mut text = String::new();
            for i in 0..count {
                writeln!(text, "export function value{i}() {{}}")?;
            }
            fs::write(root.path().join("src/lib.js"), text)?;
            commit_all(root.path(), "grow one file");
            let repository = Repository::open(root.path())?;
            let head = repository.resolve("HEAD")?;
            let mut selected = repository.select_source(GitSourceState::Commit(head), None)?;
            for _ in 0..count {
                assert!(selected.covers("src/lib.js"));
            }
            let buffers = selected
                .repository
                .inner
                .set_freelist(None)
                .unwrap_or_default();
            let bytes = buffers.iter().map(Vec::capacity).sum::<usize>();
            eprintln!(
                "{count} lookups held {} buffers, {bytes} bytes",
                buffers.len()
            );
            Ok(bytes)
        };
        let small = retained(32)?;
        let large = retained(512)?;
        // The second commit also has a parent.
        assert!(large <= 2 * small, "{small} -> {large} bytes");
        Ok(())
    }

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

    /// Recorded child commits come from their own object stores.
    #[test]
    fn a_source_below_a_gitlink_reads_the_recorded_commit() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        let child = root.path().join("cafe\u{301}");
        fs::create_dir(&child)?;
        init(&child);
        fs::write(child.join("file"), "recorded")?;
        commit_all(&child, "initial");
        git(
            root.path(),
            &["-c", "core.precomposeUnicode=false", "add", "cafe\u{301}"],
        );
        git(root.path(), &["commit", "-q", "-m", "record child"]);
        fs::write(child.join("file"), "later")?;
        commit_all(&child, "move child");
        let head = Repository::open(root.path())?.resolve("HEAD")?;
        for state in [GitSourceState::Commit(head), GitSourceState::Index] {
            let selected = Repository::open(root.path())?.select_source(state, None)?;
            assert!(selected.entry("caf\u{e9}/file").is_err());
            assert!(selected.path_state("caf\u{e9}/file").is_err());
            let file = selected.file("caf\u{e9}/file")?.ok_or("recorded file")?;
            assert_eq!(file.read_bytes(64)?, b"recorded");
        }
        Ok(())
    }

    /// Each hop uses its own recorded commit, rather than the checked out child's HEAD.
    #[test]
    fn nested_submodule_sources_follow_each_recorded_gitlink() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        let child = root.path().join("child");
        fs::create_dir(&child)?;
        init(&child);
        let nested = child.join("nested");
        fs::create_dir(&nested)?;
        init(&nested);
        fs::write(nested.join("file"), "nested recorded")?;
        commit_all(&nested, "initial");
        commit_all(&child, "record nested");
        commit_all(root.path(), "record child");
        fs::write(nested.join("file"), "nested later")?;
        commit_all(&nested, "move nested");
        let head = Repository::open(root.path())?.resolve("HEAD")?;
        for state in [GitSourceState::Commit(head), GitSourceState::Index] {
            let file = Repository::open(root.path())?
                .select_source(state, None)?
                .file("child/nested/file")?
                .ok_or("nested file")?;
            assert_eq!(file.read_bytes(64)?, b"nested recorded");
        }
        Ok(())
    }

    /// A listing and a lookup select the same submodule when two stored names compose alike.
    #[test]
    fn submodule_listing_and_lookup_keep_the_same_stored_name() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        let (first, second) = ("1".repeat(40), "2".repeat(40));
        for (folder, commit) in [("e\u{301}\u{323}", &first), ("\u{e9}\u{323}", &second)] {
            let link = format!("160000,{commit},{folder}");
            git(
                root.path(),
                &[
                    "-c",
                    "core.precomposeUnicode=false",
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &link,
                ],
            );
        }
        git(
            root.path(),
            &["commit", "-q", "-m", "record two submodules"],
        );
        let head = Repository::open(root.path())?.resolve("HEAD")?;
        for state in [GitSourceState::Commit(head), GitSourceState::Index] {
            let selected = Repository::open(root.path())?.select_source(state, None)?;
            let listing = selected.submodules()?;
            assert_eq!(listing.len(), 1);
            let listed = &listing[0];
            let (found, stored) = selected
                .repository
                .source_entry(&selected.state, listed.path())?;
            let super::SourceEntry::Gitlink(found) = found else {
                return Err("a recorded submodule".into());
            };
            assert_eq!(listed.blob_id(), found.to_string());
            assert_eq!(
                listed.stored_path(),
                stored.as_deref().unwrap_or(listed.path())
            );
            assert_eq!(listed.blob_id(), first);
        }
        Ok(())
    }

    /// The retained object store supplies files after removal of the child checkout.
    #[test]
    fn a_removed_submodule_keeps_its_recorded_sources() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        let origin = root.path().join("origin");
        fs::create_dir(&origin)?;
        init(&origin);
        fs::write(origin.join("file"), "recorded")?;
        commit_all(&origin, "initial");
        git(
            root.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "./origin",
                "child",
            ],
        );
        commit_all(root.path(), "record child");
        let head = Repository::open(root.path())?.resolve("HEAD")?;
        fs::rename(root.path().join("child"), root.path().join("moved"))?;
        let file = Repository::open(root.path())?
            .select_source(GitSourceState::Commit(head), None)?
            .file("child/file")?
            .ok_or("retained file")?;
        assert_eq!(file.read_bytes(64)?, b"recorded");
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
    fn sparse_index_establishes_staged_files_inside_and_outside_the_checkout() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        for path in ["included", "excluded"] {
            fs::create_dir(root.path().join(path))?;
            fs::write(root.path().join(path).join("file"), path)?;
        }
        fs::write(root.path().join("excluded/unchanged"), "unchanged")?;
        commit_all(root.path(), "initial");
        git(
            root.path(),
            &["sparse-checkout", "init", "--cone", "--sparse-index"],
        );
        git(root.path(), &["sparse-checkout", "set", "included"]);
        fs::write(root.path().join("included/file"), "staged inside")?;
        fs::create_dir_all(root.path().join("excluded"))?;
        fs::write(root.path().join("excluded/file"), "staged outside")?;
        git(
            root.path(),
            &["add", "--sparse", "included/file", "excluded/file"],
        );
        git(
            root.path(),
            &["sparse-checkout", "reapply", "--sparse-index"],
        );
        let repository = Repository::open(root.path())?;
        let revision = repository.resolve("HEAD")?;
        let staged = repository.select_source(GitSourceState::Index, None)?;
        let bytes = |path| -> TestResult<Vec<u8>> {
            let file = staged.entry(path)?.ok_or("staged file")?;
            Ok(staged.repository().blob_bytes(&file, 100)?)
        };
        assert!(staged.uncovered_paths().is_empty());
        assert_eq!(staged.files(&|_| true)?.len(), 3);
        assert!(staged.entry("excluded/missing")?.is_none());
        assert_eq!(bytes("included/file")?, b"staged inside");
        assert_eq!(bytes("excluded/file")?, b"staged outside");
        assert_eq!(bytes("excluded/unchanged")?, b"unchanged");
        fs::create_dir_all(root.path().join("excluded"))?;
        let nested = Repository::open(&root.path().join("excluded"))?
            .select_source(GitSourceState::Index, None)?;
        assert_eq!(
            nested.file("file")?.ok_or("nested file")?.read_bytes(100)?,
            b"staged outside"
        );
        let committed =
            Repository::open(root.path())?.select_source(GitSourceState::Commit(revision), None)?;
        assert!(committed.entry("excluded/file")?.is_some());
        Ok(())
    }

    #[test]
    fn cancellation_stops_commit_inventory_before_descending() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        fs::write(root.join("file"), "text")?;
        commit_all(root, "first");
        crate::fixture::commit_missing_subtree(root, "refs/heads/broken");
        let repository = Repository::open(root)?;
        let state = GitSourceState::Commit(repository.resolve("broken")?);
        let selection = repository.select_source(state, None)?;
        let started = std::cell::Cell::new(false);
        let result = selection.inventory_with(&|_| true, &|_| {
            if started.replace(true) {
                return errors::server::read_cancelled().fail();
            }
            Ok(())
        });
        assert_eq!(
            result.expect_err("the missing tree is never opened").slug(),
            errors::server::read_cancelled::SLUG
        );
        Ok(())
    }

    #[test]
    fn sparse_point_reads_skip_an_unrelated_unreadable_tree() -> TestResult {
        let root = tempfile::tempdir()?;
        let root = root.path();
        init(root);
        for folder in ["included", "selected", "unrelated"] {
            fs::create_dir(root.join(folder))?;
            fs::write(root.join(folder).join("file"), folder)?;
        }
        commit_all(root, "files");
        let commit = "1111111111111111111111111111111111111111";
        git(
            root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{commit},selected/child"),
            ],
        );
        git(root, &["commit", "-qm", "gitlink"]);
        git(
            root,
            &[
                "sparse-checkout",
                "set",
                "--cone",
                "--sparse-index",
                "included",
            ],
        );
        let snapshot = crate::GitIndexSource::open(root)
            .ok_or("source")?
            .snapshot()
            .ok_or("snapshot")?;
        let (tree, _) = crate::git_index::sparse_parent(&snapshot.index, "unrelated/file")
            .ok_or("sparse tree")?;
        let id = tree.id.to_string();
        let loose = root.join(".git/objects").join(&id[..2]).join(&id[2..]);
        fs::rename(&loose, root.join("unreadable"))?;
        let selection = Repository::open(root)?.select_source(GitSourceState::Index, None)?;
        assert!(selection.holds("selected/file")?);
        assert!(selection.entry("selected/file")?.is_some());
        assert!(selection.entry("included/file")?.is_some());
        assert_eq!(selection.folder_names("selected")?, ["child", "file"]);
        let (link, _) = selection
            .repository
            .source_entry(&selection.state, "selected/child")?;
        assert!(matches!(link, super::SourceEntry::Gitlink(id) if id == commit));
        assert!(selection.files(&|_| true).is_err());
        fs::rename(root.join("unreadable"), &loose)?;
        let selection = Repository::open(root)?.select_source(GitSourceState::Index, None)?;
        let charged = std::cell::Cell::new(0usize);
        let (files, links) = selection.inventory_with(&|_| true, &|bytes| {
            charged.set(charged.get() + bytes);
            Ok(())
        })?;
        assert_eq!(files.len(), 3);
        assert_eq!(links["selected/child"], commit);
        assert!(charged.get() > 0);
        let refused = selection.inventory_with(&|_| true, &|bytes| {
            if bytes > 0 {
                return errors::core::server_memory_limit().fail();
            }
            Ok(())
        });
        assert_eq!(
            refused.expect_err("listing needs room").slug(),
            errors::core::server_memory_limit::SLUG
        );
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

    /// A path of more characters than a refusal shows, short enough for every file system, with
    /// a character that a refusal escapes, and the part of it a refusal shows.
    #[cfg(unix)]
    fn long_path() -> (String, String) {
        let tail = "b".repeat(199);
        (
            format!("a\u{202e}/{tail}"),
            format!("a\\u{{202e}}/{}...", &tail[..190]),
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_refusal_shows_a_bounded_part_of_the_path() -> TestResult {
        let (path, shown) = long_path();
        let root = tempfile::tempdir()?;
        let root = root.path();
        init(root);
        fs::create_dir(root.join("a\u{202e}"))?;
        fs::write(root.join(&path), "base")?;
        commit_all(root, "initial");
        let message = |refused: Result<(), rift_error::RiftError>| {
            refused
                .expect_err("the path is refused")
                .message()
                .to_owned()
        };
        let unavailable = format!("source is not available: {shown}");
        let saved = || super::validate_saved_submodule(root, &path);
        assert_eq!(message(saved()), unavailable, "a file is no submodule");
        let selected = Repository::open(root)?
            .select_source(GitSourceState::Index, Some(&path))
            .map(|_| ());
        assert_eq!(message(selected), unavailable);

        git(root, &["checkout", "-q", "-b", "other"]);
        fs::write(root.join(&path), "theirs")?;
        commit_all(root, "edit");
        git(root, &["checkout", "-q", "main"]);
        git(root, &["rm", "-q", &path]);
        commit_all(root, "remove");
        let missing = saved().expect_err("nothing is there");
        assert!(
            missing
                .context()
                .any(|(key, value)| key == "path" && value == shown),
            "{missing}"
        );
        fs::create_dir_all(root.join(&path))?;
        assert_eq!(
            message(saved()),
            unavailable,
            "a plain folder is no submodule"
        );
        fs::remove_dir_all(root.join("a\u{202e}"))?;
        merge_conflict(root, "other");
        let index = Repository::open(root)?.select_source(GitSourceState::Index, None)?;
        let conflict = index.file(&path).expect_err("a file in conflict");
        assert_eq!(conflict.slug(), errors::server::read_source_conflict::SLUG);
        assert!(conflict.message().contains(&shown), "{conflict}");
        Ok(())
    }

    #[test]
    fn a_refusal_shows_a_bounded_part_of_a_revision() -> TestResult {
        let root = tempfile::tempdir()?;
        init(root.path());
        fs::write(root.path().join("file"), "text")?;
        commit_all(root.path(), "initial");
        let error = Repository::open(root.path())?
            .resolve(&"z".repeat(100_000))
            .expect_err("no such revision");
        let shown = format!("{}...", "z".repeat(200));
        assert_eq!(
            error.message(),
            format!("revision does not resolve: {shown}")
        );
        Ok(())
    }

    #[test]
    fn a_submodule_is_a_folder_that_no_link_leads_to() -> TestResult {
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        fs::create_dir_all(root.join("vendor/child"))?;
        fs::write(root.join("file"), "")?;
        assert!(is_saved_folder(root, "vendor/child"));
        for path in ["vendor/gone", "gone/child", "file", "file/child"] {
            assert!(!is_saved_folder(root, path), "{path}");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("vendor"), root.join("link"))?;
            assert!(!is_saved_folder(root, "link"));
            assert!(!is_saved_folder(root, "link/child"));
        }
        Ok(())
    }

    /// The caller logs a failure once it knows that the submodule is shown.
    #[test]
    fn a_checkout_that_cannot_be_opened_is_refused_without_a_log_entry() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()?;
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        for child in ["bare", "sha256", "broken"] {
            fs::create_dir(root.join(child))?;
        }
        git(
            &root.join("sha256"),
            &["init", "-q", "--object-format=sha256"],
        );
        fs::write(root.join("broken/.git"), "gitdir: nowhere\n")?;
        assert!(saved_submodule(root, "bare")?.is_none());
        assert!(saved_submodule(root, "sha256").is_err());
        assert!(saved_submodule(root, "broken").is_err());
        assert!(drain.queued_records().is_empty());
        Ok(())
    }

    #[test]
    fn an_unreadable_index_leaves_the_submodules_of_the_last_commit() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()?;
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init(root);
        let entry = "160000,1111111111111111111111111111111111111111,vendor/child";
        git(root, &["update-index", "--add", "--cacheinfo", entry]);
        git(root, &["commit", "-qm", "record a submodule"]);
        let index = root.join(".git/index");
        fs::write(&index, "not an index\n".repeat(10))?;
        for _ in 0..2 {
            assert!(
                crate::GitIndexSource::open(root).is_some_and(|source| source.snapshot().is_none())
            );
            let submodules = Repository::open(root)?.live_submodules(None);
            assert_eq!(submodules.into_keys().collect::<Vec<_>>(), ["vendor/child"]);
        }
        assert_eq!(
            drain.queued_records().len(),
            1,
            "one entry for the checkout"
        );
        fs::remove_file(&index)?;
        assert!(Repository::open(root)?.live_submodules(None).is_empty());
        Ok(())
    }

    /// The rules of the workspace can hide a submodule, and they are asked later.
    #[cfg(unix)]
    #[test]
    fn a_submodule_no_project_path_spells_is_left_out_without_a_log_entry() -> TestResult {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()?;
        let root = tempfile::tempdir()?;
        init(root.path());
        let commit = "1111111111111111111111111111111111111111";
        for path in ["hidden\\child", "vendor/child"] {
            let entry = format!("160000,{commit},{path}");
            git(
                root.path(),
                &["update-index", "--add", "--cacheinfo", &entry],
            );
        }
        git(root.path(), &["commit", "-qm", "record submodules"]);
        let revision = Repository::open(root.path())?.resolve("HEAD")?;
        for state in [GitSourceState::Index, GitSourceState::Commit(revision)] {
            let selection = Repository::open(root.path())?.select_source(state, None)?;
            let (files, submodules) = selection.inventory(&|_| true)?;
            assert!(files.is_empty());
            let expected = ("vendor/child".to_owned(), commit.to_owned());
            assert_eq!(submodules.into_iter().collect::<Vec<_>>(), [expected]);
        }
        let records = drain.queued_records();
        assert!(
            !records
                .iter()
                .any(|record| record.fields().contains("hidden")),
            "{records:?}"
        );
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
