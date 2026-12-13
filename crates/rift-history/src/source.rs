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
