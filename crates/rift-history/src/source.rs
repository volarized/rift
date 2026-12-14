//! Exact Git entries for local source reads.

use gix::bstr::ByteSlice as _;
use gix::index::entry::{Flags, Mode};
use gix::objs::tree::EntryKind;
use rift_error::{RiftError, errors};

use crate::{Repository, ResolvedRevision, TreeFile};

/// The Git state whose entries supply a source read.
#[derive(Debug, Clone)]
pub enum GitSourceState {
    /// Unconflicted stage-0 entries in the selected checkout's index.
    Index,
    /// Entries in one resolved commit, independent of later ref changes.
    Commit(ResolvedRevision),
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
    /// Resolves a regular file, following only gitlinks recorded in `state`.
    ///
    /// `submodule` is relative to this repository's workspace root. Each child uses
    /// the commit recorded by its parent, including an index parent's stage-0 gitlink.
    /// The initialized child checkout supplies its object store, never its file bytes.
    /// Work is bounded by the validated address's path components.
    ///
    /// # Errors
    /// Refuses invalid paths, symlinks, unmerged entries and unavailable child repositories.
    pub fn source_file(
        self,
        state: GitSourceState,
        submodule: Option<&str>,
        path: &str,
    ) -> Result<GitSourceFile, RiftError> {
        validate_path(path)?;
        let state = match state {
            GitSourceState::Index => SelectedState::Index(
                self.inner
                    .index()
                    .map_err(|error| storage("read source index", error))?,
            ),
            GitSourceState::Commit(revision) => SelectedState::Commit(revision),
        };
        let (repository, state) = self.source_repository(state, submodule)?;
        let SourceEntry::File { id, executable } = repository.source_entry(&state, path)? else {
            return Err(unavailable(path));
        };
        Ok(GitSourceFile {
            repository,
            file: TreeFile {
                path: path.to_owned(),
                blob: id,
                executable,
            },
        })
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
            GitSourceState::Index => SelectedState::Index(
                self.inner
                    .index()
                    .map_err(|error| storage("read source index", error))?,
            ),
            GitSourceState::Commit(revision) => SelectedState::Commit(revision),
        };
        let (repository, state) = self.source_repository(state, submodule)?;
        Ok((
            repository,
            match state {
                SelectedState::Index(_) => GitSourceState::Index,
                SelectedState::Commit(revision) => GitSourceState::Commit(revision),
            },
        ))
    }

    /// Selects the commit the child checkout at `submodule` has checked out, and returns
    /// the child repository that stores it. The child's own working files are not read.
    ///
    /// # Errors
    /// Refuses invalid paths, a path that is not an initialized child checkout, and a
    /// child whose `HEAD` names no commit.
    pub fn child_checkout(self, submodule: &str) -> Result<(Self, GitSourceState), RiftError> {
        validate_path(submodule)?;
        check_directories(self.root(), submodule)?;
        let repository = Self::open(&self.root().join(submodule))?;
        if repository.worktree_root() != repository.root() {
            return Err(unavailable(submodule));
        }
        let head = repository.resolve("HEAD")?;
        Ok((repository, GitSourceState::Commit(head)))
    }

    /// Lists the regular files `state` holds below this workspace that `includes` keeps,
    /// sorted by path, each named by the blob its entry records.
    ///
    /// A commit lists its tree; the index lists its unconflicted entries, leaving out
    /// entries only intended to add. Both refuse a state over `entries_max` entries rather
    /// than truncating it.
    ///
    /// # Errors
    /// Returns [`RiftError`] for an unreadable object store or index, a non-UTF-8 path
    /// inside the workspace, or a state over the entry bound.
    pub fn state_files(
        &self,
        state: &GitSourceState,
        includes: &dyn Fn(&str) -> bool,
        entries_max: usize,
    ) -> Result<Vec<TreeFile>, RiftError> {
        match state {
            GitSourceState::Commit(revision) => self.tree_files(revision, includes, entries_max),
            GitSourceState::Index => self.index_files(includes, entries_max),
        }
    }

    fn index_files(
        &self,
        includes: &dyn Fn(&str) -> bool,
        entries_max: usize,
    ) -> Result<Vec<TreeFile>, RiftError> {
        let index = self
            .inner
            .index()
            .map_err(|error| storage("read source index", error))?;
        if index.entries().len() > entries_max {
            return errors::history::tree_too_large()
                .limit("revision_tree_entries_max")
                .entries_max(entries_max)
                .fail();
        }
        let mut files = Vec::new();
        for entry in index.entries() {
            let executable = match entry.mode {
                Mode::FILE => false,
                Mode::FILE_EXECUTABLE => true,
                _ => continue,
            };
            if entry.flags.stage() != gix::index::entry::Stage::Unconflicted
                || entry.flags.contains(Flags::INTENT_TO_ADD)
            {
                continue;
            }
            let Some(path) = self.workspace_relative(entry.path(&index))? else {
                continue;
            };
            if includes(&path) {
                files.push(TreeFile {
                    path,
                    blob: entry.id,
                    executable,
                });
            }
        }
        files.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(files)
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
            match self.source_entry(&state, &hop)? {
                SourceEntry::Directory => {}
                SourceEntry::Gitlink(id) => {
                    let child = self.root().join(&hop);
                    check_directories(self.root(), &hop)?;
                    let repository = Self::open(&child)?;
                    if repository.worktree_root() != repository.root() {
                        return Err(unavailable(submodule));
                    }
                    state = SelectedState::Commit(repository.resolve(&id.to_string())?);
                    self = repository;
                    hop.clear();
                }
                SourceEntry::File { .. } => return Err(unavailable(submodule)),
            }
        }
        if !hop.is_empty() {
            return Err(unavailable(submodule));
        }
        Ok((self, state))
    }

    fn source_entry(&self, state: &SelectedState, path: &str) -> Result<SourceEntry, RiftError> {
        let path = if self.prefix.is_empty() {
            path.to_owned()
        } else {
            format!("{}/{path}", self.prefix)
        };
        match state {
            SelectedState::Index(index) => {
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
                    None => return Err(unavailable(&path)),
                };
                if entry.flags.contains(Flags::INTENT_TO_ADD) {
                    return Err(unavailable(&path));
                }
                Ok(match entry.mode {
                    Mode::FILE | Mode::FILE_EXECUTABLE => SourceEntry::File {
                        id: entry.id,
                        executable: entry.mode == Mode::FILE_EXECUTABLE,
                    },
                    Mode::COMMIT => SourceEntry::Gitlink(entry.id),
                    Mode::DIR => SourceEntry::Directory,
                    _ => return Err(unavailable(&path)),
                })
            }
            SelectedState::Commit(revision) => {
                let tree = self.commit_tree(revision)?;
                let entry = tree
                    .lookup_entry(path.split('/').map(str::as_bytes))
                    .map_err(|error| storage("read source tree entry", error))?
                    .ok_or_else(|| unavailable(&path))?;
                let id = entry.object_id();
                Ok(match entry.mode().kind() {
                    EntryKind::Blob | EntryKind::BlobExecutable => SourceEntry::File {
                        id,
                        executable: entry.mode().is_executable(),
                    },
                    EntryKind::Tree => SourceEntry::Directory,
                    EntryKind::Commit => SourceEntry::Gitlink(id),
                    EntryKind::Link => return Err(unavailable(&path)),
                })
            }
        }
    }
}

enum SelectedState {
    Index(gix::worktree::Index),
    Commit(ResolvedRevision),
}

enum SourceEntry {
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
    use std::fs;

    use rift_error::errors;

    use super::GitSourceState;
    use crate::{Repository, fixture};

    #[test]
    fn index_files_list_unconflicted_blobs_and_refuse_past_the_bound() {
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
        let repository = Repository::open(root).expect("repository");
        let files = repository
            .state_files(&GitSourceState::Index, &|path| path != "committed.rs", 3)
            .expect("index files");
        assert_eq!(
            files.iter().map(crate::TreeFile::path).collect::<Vec<_>>(),
            ["staged.rs"]
        );
        let staged = repository.blob_bytes(&files[0], 1024).expect("staged blob");
        assert_eq!(staged, b"pub fn staged() {}\n");
        let error = repository
            .state_files(&GitSourceState::Index, &|_| true, 2)
            .expect_err("three entries refuse a two-entry bound");
        assert_eq!(error.slug(), errors::history::tree_too_large::SLUG);
    }

    #[test]
    fn a_child_checkout_selects_its_head_and_refuses_a_plain_directory() {
        let directory = tempfile::tempdir().expect("workspace");
        let root = directory.path();
        fixture::init(root);
        fs::create_dir_all(root.join("plain")).expect("plain directory");
        fs::write(root.join("plain/file.rs"), "pub fn plain() {}\n").expect("plain file");
        fixture::commit_all(root, "initial");
        let child = root.join("child");
        fs::create_dir_all(&child).expect("child directory");
        fixture::init(&child);
        fs::write(child.join("lib.rs"), "pub fn child() {}\n").expect("child file");
        fixture::commit_all(&child, "child");
        let (repository, state) = Repository::open(root)
            .expect("repository")
            .child_checkout("child")
            .expect("child checkout");
        assert!(repository.root().ends_with("child"));
        let files = repository
            .state_files(&state, &|_| true, 16)
            .expect("child files");
        assert_eq!(
            files.iter().map(crate::TreeFile::path).collect::<Vec<_>>(),
            ["lib.rs"]
        );
        for path in ["plain", "absent", "plain/file.rs"] {
            assert!(
                Repository::open(root)
                    .expect("repository")
                    .child_checkout(path)
                    .is_err(),
                "{path} is no child checkout"
            );
        }
    }
}
