//! One workspace's git repository, opened in place for revision-addressed reads.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rift_core::FileStat;
use rift_error::{RiftError, ctx, errors};

use crate::spelling::{FolderNames, StoredEntry, WorkspaceFolder, served_form, served_one};
use crate::status::RacyFiles;

const SUBMODULES_OPERATION: &str = "index.submodules";

/// Most entries of `.gitmodules` one process writes to its log.
const SUBMODULES_LOGGED_MAX: usize = 256;

static SUBMODULES_LEFT_OUT: rift_tracing::Mentions =
    rift_tracing::Mentions::new(SUBMODULES_OPERATION, SUBMODULES_LOGGED_MAX);

/// The setting that reads the Git index without hashing the file to verify its checksum.
const SKIP_INDEX_CHECKSUM: &str = "index.skipHash=true";
/// Most files [`Repository::working_tree_rows`] answers.
const WORKING_TREE_ROWS_MAX: usize = 512;
/// Most path bytes the files of [`Repository::working_tree_rows`] have together.
const WORKING_TREE_PATH_BYTES_MAX: usize = 64 * 1024;

const OBJECT_FORMAT_OPERATION: &str = "index.object_format";

/// Most repositories in an unread object format one process writes to its log.
const OBJECT_FORMATS_LOGGED_MAX: usize = 256;

static OBJECT_FORMATS_UNREAD: rift_tracing::Mentions =
    rift_tracing::Mentions::new(OBJECT_FORMAT_OPERATION, OBJECT_FORMATS_LOGGED_MAX);

/// Most repositories with an unreadable index one process writes to its log.
const INDEXES_LOGGED_MAX: usize = 256;

static INDEXES_UNREAD: rift_tracing::Mentions =
    rift_tracing::Mentions::new(SUBMODULES_OPERATION, INDEXES_LOGGED_MAX);

/// The files where a working tree differs from its `HEAD` commit, each with its stat record,
/// or `None` where no file is. Paths are relative to the working tree's root.
pub type WorkingTreeRows = BTreeMap<String, Option<FileStat>>;

/// The commit a Git state records for each submodule below the workspace, by its path there.
pub type RecordedSubmodules = BTreeMap<String, String>;

/// One revision resolved to the commit it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRevision {
    pub(crate) commit: gix::ObjectId,
}

impl ResolvedRevision {
    /// The full lowercase hex commit id - the durable spelling the
    /// repository records for this revision.
    #[must_use]
    pub fn commit_id(&self) -> String {
        self.commit.to_string()
    }
}

/// One committed regular file inside the workspace: its workspace-relative
/// path and the blob that holds its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeFile {
    pub(crate) path: String,
    /// The name Git stores, where it differs from `path`.
    pub(crate) stored: Option<Box<str>>,
    pub(crate) blob: gix::ObjectId,
    pub(crate) executable: bool,
}

impl TreeFile {
    /// The workspace-relative path, forward-slash separated.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The path Git stores the file under. It differs from [`Self::path`], which is in composed
    /// Unicode, when the stored name is not.
    #[must_use]
    pub fn stored_path(&self) -> &str {
        self.stored.as_deref().unwrap_or(&self.path)
    }

    /// Whether the tree entry has Git's executable file mode.
    #[must_use]
    pub const fn executable(&self) -> bool {
        self.executable
    }

    /// The blob's full lowercase hex object id - the durable spelling for
    /// the exact committed bytes, usable as a content cache key.
    #[must_use]
    pub fn blob_id(&self) -> String {
        self.blob.to_string()
    }

    /// The blob's object id, as a file identity names it.
    ///
    /// # Panics
    ///
    /// Panics when the repository uses an object format other than SHA-1, which the
    /// workspace's Git access does not enable.
    #[must_use]
    pub fn blob(&self) -> rift_core::GitBlobId {
        rift_core::GitBlobId::from_bytes(
            <[u8; 20]>::try_from(self.blob.as_bytes()).expect("the enabled object format is SHA-1"),
        )
    }
}

/// The tree of a commit, and the names read in its folders so far.
pub(crate) type NamedTree<'tree, 'repo> = (&'tree gix::Tree<'repo>, &'tree FolderNames);

/// The git repository that versions one workspace root.
///
/// The workspace may sit below the repository's working-tree root; listings
/// then serve only entries inside the workspace, re-relativized to it.
#[derive(Debug)]
pub struct Repository {
    pub(crate) inner: gix::Repository,
    root: PathBuf,
    worktree_root: PathBuf,
    git_directory: PathBuf,
    pub(crate) common_directory: PathBuf,
    /// The workspace root's forward-slash path inside the repository's
    /// working tree; empty when the workspace is that root.
    pub(crate) prefix: String,
    /// The same folder, as the names Git stores are compared with it.
    pub(crate) workspace: WorkspaceFolder,
}

impl Repository {
    /// Opens the repository that versions `root`, discovering it upward the
    /// way git itself does.
    ///
    /// Reads of its index do not verify the index file's trailing checksum, so no read
    /// hashes the whole file; [`GitIndexSource`](crate::GitIndexSource) reads it the same way.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when no repository versions `root`, or when
    /// the filesystem cannot be read while discovering one. A repository in an
    /// object format this build does not read, such as SHA-256, returns `object_format`.
    pub fn open(root: &Path) -> Result<Self, RiftError> {
        Self::open_noting(root, log_unread_object_format)
    }

    /// The repository that versions `root`, or none for a folder that is read live only.
    ///
    /// # Errors
    ///
    /// As [`Self::open`], for a repository that cannot be opened.
    pub fn discover(root: &Path) -> Result<Option<Self>, RiftError> {
        match Self::open(root) {
            Ok(repository) => Ok(Some(repository)),
            Err(error) if crate::is_live_only(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Discover a repository before choosing where to keep workspace state.
    /// A vanished repository inside a linked checkout must not create local
    /// state there. An unreadable object format still admits live files.
    ///
    /// # Errors
    /// As [`Self::discover`], also refusing a linked checkout that lost its repository.
    pub fn discover_for_storage(root: &Path) -> Result<Option<Self>, RiftError> {
        match Self::open(root) {
            Err(error)
                if error.slug() == errors::history::unversioned::SLUG
                    && root.ancestors().any(Self::is_linked_worktree) =>
            {
                Err(error)
            }
            Err(error) if crate::is_live_only(&error) => Ok(None),
            result => result.map(Some),
        }
    }

    /// As [`Self::open`], handing a repository in an unread object format to `unread`.
    pub(crate) fn open_noting(
        root: &Path,
        unread: fn(&Path, &gix::Error),
    ) -> Result<Self, RiftError> {
        let root = std::fs::canonicalize(root).map_err(|error| {
            errors::history::storage()
                .operation("canonicalize workspace root")
                .detail(&error)
                .error()
                .with(ctx::workspace(root))
        })?;
        let unversioned = || {
            errors::history::unversioned()
                .workspace(&root)
                .requires(
                    "a git repository - run `git init`, or omit `revision` to read the current tree",
                )
                .error()
        };
        let mut inner = gix::discover(&root).map_err(|error| {
            use gix::discover::upwards::Error;
            match error.downcast_any_ref::<Error>() {
                Some(
                    Error::NoGitRepository { .. }
                    | Error::NoGitRepositoryWithinCeiling { .. }
                    | Error::NoGitRepositoryWithinFs { .. },
                ) => unversioned(),
                _ if names_unread_object_format(&error) => {
                    unread(&root, &error);
                    errors::history::object_format().error()
                }
                _ => errors::history::storage()
                    .operation("discover repository")
                    .detail(format!("{error:#}"))
                    .error(),
            }
        })?;
        let unreadable = |error: gix::Error| {
            errors::history::storage()
                .operation("configure index reads")
                .detail(&error)
                .error()
        };
        let mut configuration = inner.config_snapshot_mut();
        configuration
            .append_config([SKIP_INDEX_CHECKSUM], gix::config::Source::Api)
            .map_err(unreadable)?;
        configuration.commit().map_err(unreadable)?;
        let workdir = inner.workdir().ok_or_else(unversioned)?;
        let workdir = std::fs::canonicalize(workdir).map_err(|error| {
            errors::history::storage()
                .operation("canonicalize repository root")
                .detail(&error)
                .error()
        })?;
        let common_directory = std::fs::canonicalize(inner.common_dir()).map_err(|error| {
            errors::history::storage()
                .operation("canonicalize repository common directory")
                .detail(&error)
                .error()
        })?;
        let git_directory = if inner.git_dir() == inner.common_dir() {
            common_directory.clone()
        } else {
            std::fs::canonicalize(inner.git_dir()).map_err(|error| {
                errors::history::storage()
                    .operation("canonicalize repository directory")
                    .detail(&error)
                    .error()
            })?
        };
        let prefix = root
            .strip_prefix(&workdir)
            .map_err(|_| unversioned())?
            .components()
            .map(|component| component.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        let workspace = WorkspaceFolder::new(&prefix, &workdir, &root);
        Ok(Self {
            inner,
            root,
            worktree_root: workdir,
            git_directory,
            common_directory,
            prefix,
            workspace,
        })
    }

    /// Refuses commit access when Git stores references in an unread format.
    /// Live files and worktree discovery need no reference reads.
    ///
    /// # Errors
    /// Returns `reference_format` for reftable repositories.
    pub fn require_history(&self) -> Result<(), RiftError> {
        crate::reference_format::ReferenceFormat::of(&self.inner).require_history()
    }

    /// Opens the retained object store of a submodule whose checkout is unavailable.
    pub(crate) fn retained_submodule(&self, folder: &str) -> Result<Self, RiftError> {
        let directory = self
            .common_directory()
            .join("modules")
            .join(&self.prefix)
            .join(folder);
        let inner = gix::open(&directory).map_err(|error| {
            errors::history::storage()
                .operation("open retained submodule")
                .detail(error)
                .error()
        })?;
        let root = self.root().join(folder);
        Ok(Self {
            workspace: WorkspaceFolder::new("", &root, &root),
            worktree_root: root.clone(),
            root,
            git_directory: directory.clone(),
            common_directory: directory,
            prefix: String::new(),
            inner,
        })
    }

    /// The canonical workspace root this repository was opened for.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The workspace-relative paths where the working tree differs from its `HEAD` commit:
    /// staged changes, edits of tracked files, and untracked files that are not ignored.
    /// Rift's own state folder is no part of the working tree.
    ///
    /// Stat records alone tell an edit, so no file is read: a tracked file written again with
    /// the same bytes is a change until Git refreshes its index.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the status cannot be read.
    pub fn working_tree_changes(&self) -> Result<BTreeSet<String>, RiftError> {
        Ok(self
            .changed_paths(RacyFiles::PassedOver)?
            .iter()
            .map(ToString::to_string)
            .collect())
    }

    /// The files where the working tree differs from its `HEAD` commit, with their stat
    /// records, for [`Self::working_tree_matches`] to compare later. `None` when more files
    /// differ than one stored state holds, or when [`Self::require_history`] refuses the
    /// commit to compare with. Reads no file: one whose stat record does not prove it
    /// unchanged is among them.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the status cannot be read.
    pub fn working_tree_rows(&self) -> Result<Option<WorkingTreeRows>, RiftError> {
        if self.require_history().is_err() {
            return Ok(None);
        }
        let paths = self.changed_paths(RacyFiles::Listed)?;
        let path_bytes = paths.iter().map(|path| path.len()).sum::<usize>();
        if paths.len() > WORKING_TREE_ROWS_MAX || path_bytes > WORKING_TREE_PATH_BYTES_MAX {
            return Ok(None);
        }
        Ok(Some(
            paths
                .iter()
                .map(|path| (path.to_string(), self.file_stat(path.as_bstr())))
                .collect(),
        ))
    }

    /// Whether the working tree still holds the files it held when `rows` was read at the
    /// same `HEAD` commit: every file that differs from the commit now is in `rows`, and
    /// every file in `rows` has the stat record stored there. A file that Git no longer
    /// reports, for example after it refreshed its index, is compared by its record too.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the status cannot be read.
    pub fn working_tree_matches(&self, rows: &WorkingTreeRows) -> Result<bool, RiftError> {
        let mut listed = BTreeSet::new();
        for path in self.changed_paths(RacyFiles::Listed)? {
            let name = path.to_string();
            if rows.get(&name) != Some(&self.file_stat(path.as_bstr())) {
                return Ok(false);
            }
            listed.insert(name);
        }
        Ok(rows
            .iter()
            .filter(|(name, _)| !listed.contains(*name))
            .all(|(name, stat)| self.file_stat(name.as_bytes().as_bstr()) == *stat))
    }

    /// The stat record of the file at `path` below the working tree's root, or `None` where
    /// no file can be read.
    fn file_stat(&self, path: &gix::bstr::BStr) -> Option<FileStat> {
        let relative = gix::path::from_bstr(path).ok()?;
        std::fs::symlink_metadata(self.worktree_root.join(relative))
            .ok()
            .as_ref()
            .map(FileStat::of)
    }

    /// The existing canonical root of this repository's main worktree.
    ///
    /// Returns `None` when the repository is bare or its main worktree is
    /// absent, unreadable, or no longer a directory.
    #[must_use]
    pub fn main_worktree_root(&self) -> Option<PathBuf> {
        main_worktree_root(&self.inner)
    }

    /// The canonical Git index lock path for this workspace's worktree.
    ///
    /// Linked worktrees have separate index locks in their own Git directories.
    #[must_use]
    pub fn index_lock_path(&self) -> PathBuf {
        self.git_directory.join("index.lock")
    }

    /// The Git administrative directory private to this checkout.
    #[must_use]
    pub fn administrative_directory(&self) -> &Path {
        &self.git_directory
    }

    /// The repository-local exclusion file shared by every linked worktree.
    #[must_use]
    pub fn exclude_path(&self) -> PathBuf {
        self.common_directory().join("info/exclude")
    }

    /// Whether Git compares the names of files without their case here (`core.ignoreCase`).
    #[must_use]
    pub fn ignores_case(&self) -> bool {
        self.inner
            .config_snapshot()
            .boolean("core.ignoreCase")
            .unwrap_or(false)
    }

    /// The canonical worktree root that repository-relative exclusion patterns are matched against.
    #[must_use]
    pub fn worktree_root(&self) -> &Path {
        &self.worktree_root
    }

    /// The target of a Git file, resolved with the same size check and path rules as discovery.
    #[must_use]
    pub fn git_file_target(entry: &Path) -> Option<PathBuf> {
        gix::discover::path::from_gitdir_file(entry).ok()
    }

    /// Whether `root` itself is a linked Git worktree, excluding submodules.
    ///
    /// Classification examines the root's `.git` entry without discovering a parent.
    #[must_use]
    pub fn is_linked_worktree(root: &Path) -> bool {
        matches!(
            gix::discover::is_git(&root.join(gix::discover::DOT_GIT_DIR)),
            Ok(gix::discover::repository::Kind::WorkTree {
                linked_git_dir: Some(_),
            })
        )
    }

    /// The initialized submodule folders inside this workspace.
    ///
    /// As for Git, an entry of `.gitmodules` without a path inside the repository names no
    /// submodule. The log names it once.
    ///
    /// # Errors
    /// Reports unreadable submodule configuration.
    pub fn submodule_paths(&self) -> Result<Vec<PathBuf>, RiftError> {
        let modules = self.inner.submodules().map_err(|error| {
            errors::history::storage()
                .operation("read submodules")
                .detail(&error)
                .error()
        })?;
        let mut paths: Vec<_> = modules
            .into_iter()
            .flatten()
            .filter_map(|module| self.submodule_folder(&module))
            .filter(|path| path.starts_with(&self.root) && path.join(".git").exists())
            .collect();
        paths.sort();
        Ok(paths)
    }

    fn submodule_folder(&self, module: &gix::Submodule<'_>) -> Option<PathBuf> {
        let reason = match module.path() {
            Ok(path) => match gix::path::from_bstring(path) {
                Ok(path) => return Some(self.worktree_root.join(path)),
                Err(error) => error.to_string(),
            },
            Err(error) => error.to_string(),
        };
        let root = self.worktree_root.display();
        let name = module.name();
        if SUBMODULES_LEFT_OUT.first(&format!("{root}:{name}")) {
            rift_tracing::warn!(
                component = "index",
                operation = SUBMODULES_OPERATION,
                root = %root,
                submodule = %name,
                reason = reason,
                "an entry of .gitmodules without a usable path is left out"
            );
        }
        None
    }

    /// Resolves one revision spelling - a branch, tag, or commit id - to
    /// the commit it names.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the spelling resolves to nothing, or to
    /// an object that is not a commit.
    pub fn resolve(&self, rev: &str) -> Result<ResolvedRevision, RiftError> {
        self.require_history()?;
        let unknown = || {
            errors::history::revision_unknown()
                .rev(rift_core::excerpt(rev))
                .requires("a revision the repository resolves - a branch, tag, or commit id")
                .error()
        };
        let id = self
            .inner
            .rev_parse_single(rev.as_bytes().as_bstr())
            .map_err(|_| unknown())?;
        let object = id.object().map_err(|_| unknown())?;
        let commit = object
            .peel_to_kind(gix::object::Kind::Commit)
            .map_err(|_| {
                errors::history::revision_not_commit()
                    .rev(rift_core::excerpt(rev))
                    .resolved_kind(object_kind(&self.inner, id.detach()))
                    .requires("a revision that names a commit")
                    .error()
            })?;
        Ok(ResolvedRevision { commit: commit.id })
    }

    /// Lists the revision's committed regular files inside the workspace
    /// whose workspace-relative path passes `includes`, sorted by path.
    ///
    /// Symbolic links and submodules are never listed, and neither is a file whose name no
    /// project path can spell.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an unreadable object store.
    pub fn tree_files(
        &self,
        revision: &ResolvedRevision,
        includes: &dyn Fn(&str) -> bool,
    ) -> Result<Vec<TreeFile>, RiftError> {
        self.tree_entries(revision, includes, false)
    }

    /// Lists either regular files or gitlinks with the same spelling selection.
    pub(crate) fn tree_entries(
        &self,
        revision: &ResolvedRevision,
        includes: &dyn Fn(&str) -> bool,
        gitlinks: bool,
    ) -> Result<Vec<TreeFile>, RiftError> {
        self.list_tree(revision, includes, gitlinks, None, &|_| Ok(()))
    }

    /// The files and gitlinks of a revision in one cancellable walk.
    pub(crate) fn tree_inventory(
        &self,
        revision: &ResolvedRevision,
        includes: &dyn Fn(&str) -> bool,
        check: &dyn Fn(usize) -> Result<(), RiftError>,
    ) -> Result<(Vec<TreeFile>, RecordedSubmodules), RiftError> {
        let mut recorded = RecordedSubmodules::new();
        let files = self.list_tree(revision, includes, false, Some(&mut recorded), check)?;
        Ok((files, recorded))
    }

    fn list_tree(
        &self,
        revision: &ResolvedRevision,
        includes: &dyn Fn(&str) -> bool,
        gitlinks: bool,
        recorded: Option<&mut RecordedSubmodules>,
        check: &dyn Fn(usize) -> Result<(), RiftError>,
    ) -> Result<Vec<TreeFile>, RiftError> {
        check(0)?;
        let tree = self.commit_tree(revision)?;
        let mut listing = TreeListing {
            repository: self,
            includes,
            gitlinks,
            recorded,
            check,
            error: None,
            paths: gix::traverse::tree::Recorder::default(),
            files: Vec::new(),
        };
        tree.traverse().depthfirst(&mut listing).map_err(|error| {
            errors::history::storage()
                .operation("walk commit tree")
                .detail(&error)
                .error()
        })?;
        if let Some(error) = listing.error {
            return Err(error);
        }
        self.keep_one_per_path(&mut listing.files);
        Ok(listing.files)
    }

    /// The path in the workspace of the submodule stored as `filepath`, beside its commit. A
    /// path without one is not logged: the rules of the workspace may hide the submodule.
    pub(crate) fn recorded_submodule(
        &self,
        filepath: &[u8],
        commit: gix::ObjectId,
    ) -> Option<(String, String)> {
        let path = self.workspace.served_path(filepath)?;
        let path = rift_core::ProjectPath::new(path.into_owned()).ok()?;
        Some((path.as_str().to_owned(), commit.to_string()))
    }

    /// The submodules of `HEAD`, for a checkout whose index file cannot be read; none without
    /// such a file. The log names the checkout once.
    pub(crate) fn submodules_without_index(&self) -> RecordedSubmodules {
        if !self.inner.index_path().exists() {
            return RecordedSubmodules::new();
        }
        let root = self.root.display();
        if INDEXES_UNREAD.first(&root.to_string()) {
            rift_tracing::warn!(
                component = "index",
                operation = SUBMODULES_OPERATION,
                root = %root,
                "Git's index cannot be read: the submodules are those of the last commit"
            );
        }
        self.resolve("HEAD")
            .and_then(|head| self.tree_inventory(&head, &|_| false, &|_| Ok(())))
            .map(|(_, submodules)| submodules)
            .unwrap_or_default()
    }

    /// The revision's committed regular file at one workspace-relative path; `None` for an
    /// absent path, a directory, a symbolic link, or a submodule.
    ///
    /// The lookup descends only the tree entries along `path`, so its cost follows the
    /// path's depth, never the size of the commit tree.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an unreadable object store.
    #[must_use = "the committed file answers the lookup"]
    pub fn tree_file(
        &self,
        revision: &ResolvedRevision,
        path: &str,
    ) -> Result<Option<TreeFile>, RiftError> {
        let tree = self.commit_tree(revision)?;
        self.served_file((&tree, &FolderNames::default()), path)
    }

    /// The regular file the tree of a commit serves at the workspace's `path`.
    pub(crate) fn served_file(
        &self,
        tree: NamedTree<'_, '_>,
        path: &str,
    ) -> Result<Option<TreeFile>, RiftError> {
        let entry = self.stored_entry(tree, path).map_err(|error| {
            errors::history::storage()
                .operation("read tree entry")
                .detail(&error)
                .error()
        })?;
        Ok(entry.and_then(|entry| self.file_of(path, &entry)))
    }

    /// The entry Rift serves at the workspace's `path` in the tree of a commit.
    ///
    /// Only a path beyond ASCII reads the names in the folders along it, each folder once for
    /// as long as the names are held.
    pub(crate) fn stored_entry(
        &self,
        (tree, names): NamedTree<'_, '_>,
        path: &str,
    ) -> gix::Result<Option<StoredEntry>> {
        let entry = self.walk_entry((tree, names), path)?;
        let depth = self.workspace.path_of(path).split('/').count();
        Ok(entry.filter(|entry| entry.path.split('/').count() == depth))
    }

    /// The entry at `path`, or the non-folder entry where the walk stopped.
    pub(crate) fn walk_entry(
        &self,
        (tree, names): NamedTree<'_, '_>,
        path: &str,
    ) -> gix::Result<Option<StoredEntry>> {
        let full = self.workspace.path_of(path);
        if full.is_ascii() {
            return entry_named(tree, &full);
        }
        let entries = names.walk(&self.inner, tree.id, self.workspace.names(path, true))?;
        let depth = full.split('/').count();
        let reaches = entries
            .iter()
            .any(|entry| entry.path.split('/').count() == depth);
        let entries = entries
            .into_iter()
            .filter(|entry| !reaches || entry.path.split('/').count() == depth)
            .collect();
        Ok(served_one(entries, &full))
    }

    /// The regular file that `entry` is, served at `path`.
    pub(crate) fn file_of(&self, path: &str, entry: &StoredEntry) -> Option<TreeFile> {
        entry.mode.is_blob().then(|| TreeFile {
            path: path.to_owned(),
            stored: self.stored_name(path, entry.path.as_bytes()),
            blob: entry.id,
            executable: entry.mode.is_executable(),
        })
    }

    /// The count of one committed file's bytes, which its object's header tells.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an unreadable object store.
    pub fn blob_length(&self, file: &TreeFile) -> Result<u64, RiftError> {
        let header = self.inner.find_header(file.blob).map_err(|error| {
            errors::history::storage()
                .operation("read blob header")
                .detail(&error)
                .error()
        })?;
        Ok(header.size())
    }

    /// Reads one committed file's bytes, refusing a blob over `bytes_max`
    /// before loading it.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an oversized blob or an unreadable
    /// object store.
    pub fn blob_bytes(&self, file: &TreeFile, bytes_max: usize) -> Result<Vec<u8>, RiftError> {
        let length = self.blob_length(file)?;
        if length > bytes_max as u64 {
            return errors::history::blob_too_large()
                .path(Path::new(&file.path))
                .bytes_max(bytes_max)
                .size(length)
                .fail();
        }
        let object = self.inner.find_object(file.blob).map_err(|error| {
            errors::history::storage()
                .operation("read blob")
                .detail(&error)
                .error()
        })?;
        Ok(object.detach().data)
    }

    /// The tree one resolved revision's commit points at.
    pub(crate) fn commit_tree(
        &self,
        revision: &ResolvedRevision,
    ) -> Result<gix::Tree<'_>, RiftError> {
        self.inner
            .find_commit(revision.commit)
            .map_err(|error| {
                errors::history::storage()
                    .operation("read commit")
                    .detail(&error)
                    .error()
            })?
            .tree()
            .map_err(|error| {
                errors::history::storage()
                    .operation("read commit tree")
                    .detail(&error)
                    .error()
            })
    }

    /// The workspace-relative form of one repository-relative path that `includes` selects:
    /// `None` when the path lies outside the workspace, or when no project path can spell it.
    /// It is owned where the stored name is not in composed Unicode.
    pub(crate) fn selected_name<'path>(
        &self,
        filepath: &'path [u8],
        includes: &dyn Fn(&str) -> bool,
    ) -> Option<Cow<'path, str>> {
        let folder = self.common_directory();
        selected_name(folder, filepath, &self.workspace, includes)
    }

    /// The stored name behind `path`, which [`Self::selected_name`] read from `filepath`,
    /// where the two differ.
    pub(crate) fn stored_name(&self, path: &str, filepath: &[u8]) -> Option<Box<str>> {
        self.workspace.stored_name(path, filepath)
    }

    /// Sorts `files`, which come in the order Git holds them, by path and leaves one for each.
    /// Of two spellings the composed one is kept, and otherwise the first; the log names the
    /// other.
    pub(crate) fn keep_one_per_path(&self, files: &mut Vec<TreeFile>) {
        files.sort_by(|left, right| {
            (&left.path, left.stored.is_some()).cmp(&(&right.path, right.stored.is_some()))
        });
        files.dedup_by(|file, kept| {
            let is_second = file.stored.is_some() && file.path == kept.path;
            if is_second {
                crate::names::log_second_spelling(self.common_directory(), file.stored_path());
            }
            is_second
        });
    }
}

/// Keep Git's path stack and only the selected entries. A refusal stops
/// descent immediately, even in a subtree with no visible files.
struct TreeListing<'a> {
    repository: &'a Repository,
    includes: &'a dyn Fn(&str) -> bool,
    gitlinks: bool,
    recorded: Option<&'a mut RecordedSubmodules>,
    check: &'a dyn Fn(usize) -> Result<(), RiftError>,
    error: Option<RiftError>,
    paths: gix::traverse::tree::Recorder,
    files: Vec<TreeFile>,
}

impl TreeListing<'_> {
    fn proceed(&mut self) -> gix::traverse::tree::visit::Action {
        match (self.check)(0) {
            Ok(()) => std::ops::ControlFlow::Continue(true),
            Err(error) => {
                self.error = Some(error);
                std::ops::ControlFlow::Break(())
            }
        }
    }
}

impl gix::traverse::tree::Visit for TreeListing<'_> {
    fn pop_back_tracked_path_and_set_current(&mut self) {
        self.paths.pop_back_tracked_path_and_set_current();
    }

    fn pop_front_tracked_path_and_set_current(&mut self) {
        self.paths.pop_front_tracked_path_and_set_current();
    }

    fn push_back_tracked_path_component(&mut self, component: &gix::bstr::BStr) {
        self.paths.push_back_tracked_path_component(component);
    }

    fn push_path_component(&mut self, component: &gix::bstr::BStr) {
        self.paths.push_path_component(component);
    }

    fn pop_path_component(&mut self) {
        self.paths.pop_path_component();
    }

    fn visit_tree(
        &mut self,
        _: &gix::objs::tree::EntryRef<'_>,
    ) -> gix::traverse::tree::visit::Action {
        self.proceed()
    }

    fn visit_nontree(
        &mut self,
        entry: &gix::objs::tree::EntryRef<'_>,
    ) -> gix::traverse::tree::visit::Action {
        self.proceed()?;
        let raw = self.paths.path();
        if entry.mode.is_commit()
            && let Some(recorded) = &mut self.recorded
            && let Some((path, commit)) = self
                .repository
                .recorded_submodule(raw, entry.oid.to_owned())
        {
            recorded.insert(path, commit);
        }
        let selected = if self.gitlinks {
            entry.mode.is_commit()
        } else {
            entry.mode.is_blob()
        };
        if selected && let Some(path) = self.repository.selected_name(raw, self.includes) {
            self.files.push(TreeFile {
                stored: self.repository.stored_name(&path, raw),
                path: path.into_owned(),
                blob: entry.oid.to_owned(),
                executable: entry.mode.is_executable(),
            });
        }
        std::ops::ControlFlow::Continue(true)
    }
}

/// Whether `error` says that this build does not read the object format of a repository.
///
/// The library marks a later repository version as unsupported too, which Git refuses as
/// well, so the configuration key decides.
fn names_unread_object_format(error: &gix::Error) -> bool {
    use gix::config::tree::{Extensions, Key as _};

    let object_format: gix::error::MetadataValue = Extensions::OBJECT_FORMAT.logical_name().into();
    error.is_unsupported() && error.metadata_merged().get("key") == Some(&object_format)
}

/// Names in the log, once, the folder `root` whose repository is not read.
fn log_unread_object_format(root: &Path, error: &gix::Error) {
    let root = root.display();
    if OBJECT_FORMATS_UNREAD.first(&root.to_string()) {
        rift_tracing::warn!(
            component = "index",
            operation = OBJECT_FORMAT_OPERATION,
            root = %root,
            reason = format!("{error:#}"),
            "the repository's object format is not supported: its folder is served without Git"
        );
    }
}

/// Looks through folders alone: a gitlink belongs to another object store.
pub(crate) fn entry_named(tree: &gix::Tree<'_>, path: &str) -> gix::Result<Option<StoredEntry>> {
    // A cloned root would return a new buffer to the repository on every walk.
    // Borrow it and load only the folders below it.
    let mut folder = None;
    let mut stored = String::new();
    let mut names = path.split('/').peekable();
    while let Some(name) = names.next() {
        let Some(entry) = folder.as_ref().unwrap_or(tree).find_entry(name) else {
            return Ok(None);
        };
        if !stored.is_empty() {
            stored.push('/');
        }
        stored.push_str(name);
        if names.peek().is_none() || !entry.mode().is_tree() {
            return Ok(Some(StoredEntry {
                path: stored,
                mode: entry.mode(),
                id: entry.object_id(),
            }));
        }
        folder = Some(entry.object().and_then(gix::Object::try_into_tree)?);
    }
    Ok(None)
}

/// [`Repository::selected_name`] for the repository whose Git folder is `folder`.
///
/// `includes` decides first, so a file the workspace does not select is no matter for the
/// log. It can't be asked about bytes that are not UTF-8.
fn selected_name<'path>(
    folder: &Path,
    filepath: &'path [u8],
    workspace: &WorkspaceFolder,
    includes: &dyn Fn(&str) -> bool,
) -> Option<Cow<'path, str>> {
    let below = workspace.below(filepath)?;
    match std::str::from_utf8(below).ok().and_then(served_form) {
        Some(served) => selected_text(folder, served.as_bytes(), includes)
            .map(|path| Cow::Owned(path.to_owned())),
        None => selected_text(folder, below, includes).map(Cow::Borrowed),
    }
}

/// [`selected_name`] of a path in the workspace as it is spelled.
fn selected_text<'path>(
    folder: &Path,
    path: &'path [u8],
    includes: &dyn Fn(&str) -> bool,
) -> Option<&'path str> {
    if std::str::from_utf8(path).is_ok_and(|text| !includes(text)) {
        return None;
    }
    crate::served_name(folder, path)
}

/// The bytes of `filepath` below the workspace prefix, or `None` for a path
/// outside the workspace. An empty prefix - the workspace at the repository
/// root - keeps every path.
pub(crate) fn strip_workspace_prefix<'a>(filepath: &'a [u8], prefix: &[u8]) -> Option<&'a [u8]> {
    if prefix.is_empty() {
        return Some(filepath);
    }
    filepath.strip_prefix(prefix)?.strip_prefix(b"/")
}

/// The name and email address `commit`'s author line records, trimmed of the
/// whitespace the signature parser keeps.
pub(crate) fn commit_author(commit: &gix::Commit<'_>) -> Result<(String, String), RiftError> {
    let author = commit.author().map_err(|error| {
        errors::history::storage()
            .operation("read commit author")
            .detail(error)
            .error()
    })?;
    Ok((
        author.name.to_str_lossy().trim().to_owned(),
        author.email.to_str_lossy().trim().to_owned(),
    ))
}

/// One tree's entries, as the comparison reads them.
pub(crate) fn tree_entries<'tree>(tree: &'tree gix::Tree<'_>) -> gix::objs::TreeRefIter<'tree> {
    gix::objs::TreeRefIter::from_bytes(&tree.data, tree.id.kind())
}

type BlobState = (gix::ObjectId, bool);

/// One blob path two trees hold differently, with the blob id each side
/// holds there.
#[derive(Debug)]
pub(crate) struct RecordedChange {
    pub(crate) path: String,
    /// Whether a side stores the file under a name that is not `path`. The comparison goes by
    /// stored names, so what each side serves at `path` is then looked up.
    pub(crate) respelled: bool,
    pub(crate) old: Option<BlobState>,
    pub(crate) new: Option<BlobState>,
}

impl RecordedChange {
    /// The blob id each side of one visited tree difference holds: an entry
    /// that is no blob on a side - a tree, a symbolic link, a submodule -
    /// holds none there.
    ///
    /// Each side is read from its own mode. gix reports a file turned into a
    /// link as one modification, "turning a file into a symbolic link adjusts
    /// its mode" (`gix-diff-0.66.0/src/tree/visit.rs:43`), and
    /// `Change::entry_mode` answers the new side's mode alone.
    fn blob_sides(
        change: &gix::diff::tree::visit::Change,
    ) -> (Option<BlobState>, Option<BlobState>) {
        use gix::diff::tree::visit::Change;
        let blob = |mode: gix::objs::tree::EntryMode, id: gix::ObjectId| {
            mode.is_blob().then_some((id, mode.is_executable()))
        };
        match change {
            Change::Addition {
                entry_mode, oid, ..
            } => (None, blob(*entry_mode, *oid)),
            Change::Deletion {
                entry_mode, oid, ..
            } => (blob(*entry_mode, *oid), None),
            Change::Modification {
                previous_entry_mode,
                previous_oid,
                entry_mode,
                oid,
            } => (
                blob(*previous_entry_mode, *previous_oid),
                blob(*entry_mode, *oid),
            ),
        }
    }
}

/// Records every changed regular file accepted by the workspace policy.
pub(crate) struct ChangedPathRecorder<'a> {
    inner: gix::diff::tree::Recorder,
    /// The Git folder of the compared repository.
    folder: &'a Path,
    workspace: &'a WorkspaceFolder,
    cancelled: &'a dyn Fn() -> bool,
    includes: &'a dyn Fn(&str) -> bool,
    changes: Vec<RecordedChange>,
}

impl<'a> ChangedPathRecorder<'a> {
    pub(crate) fn new(
        repository: &'a Repository,
        includes: &'a dyn Fn(&str) -> bool,
        cancelled: &'a dyn Fn() -> bool,
    ) -> Self {
        Self {
            inner: gix::diff::tree::Recorder::default(),
            folder: repository.common_directory(),
            workspace: &repository.workspace,
            includes,
            cancelled,
            changes: Vec::new(),
        }
    }

    /// The recorded changes, sorted by path, one per path. The comparison
    /// orders a folder's name as if it ended in `/`, so a blob that replaced a
    /// folder is one path and the folder's files are others; only a tree that
    /// names one path twice, which `git fsck` reports as `duplicateEntries`,
    /// records it twice, and its change keeps the first blob id each side
    /// names.
    pub(crate) fn into_changes(self) -> Vec<RecordedChange> {
        let mut changes = self.changes;
        changes.sort_by(|left, right| left.path.cmp(&right.path));
        let mut merged: Vec<RecordedChange> = Vec::with_capacity(changes.len());
        for change in changes {
            match merged.last_mut() {
                Some(last) if last.path == change.path => {
                    last.respelled |= change.respelled;
                    last.old = last.old.or(change.old);
                    last.new = last.new.or(change.new);
                }
                _ => merged.push(change),
            }
        }
        merged
    }

    /// The workspace-relative path this change names, or `None` for a path
    /// outside the workspace, one no project path can spell, or one the
    /// caller's predicate drops.
    fn accepted<'path>(&self, filepath: &'path [u8]) -> Option<Cow<'path, str>> {
        selected_name(self.folder, filepath, self.workspace, self.includes)
    }
}

impl gix::diff::tree::Visit for ChangedPathRecorder<'_> {
    fn pop_front_tracked_path_and_set_current(&mut self) {
        self.inner.pop_front_tracked_path_and_set_current();
    }

    fn push_back_tracked_path_component(&mut self, component: &gix::bstr::BStr) {
        self.inner.push_back_tracked_path_component(component);
    }

    fn push_path_component(&mut self, component: &gix::bstr::BStr) {
        self.inner.push_path_component(component);
    }

    fn pop_path_component(&mut self) {
        self.inner.pop_path_component();
    }

    fn visit(&mut self, change: gix::diff::tree::visit::Change) -> ChangeVisitAction {
        if (self.cancelled)() {
            return std::ops::ControlFlow::Break(());
        }
        let (old, new) = RecordedChange::blob_sides(&change);
        if old.is_none() && new.is_none() {
            // Neither side holds a file: a tree added or deleted whole is
            // announced before its blobs, which the walk goes on to announce
            // one by one, and a link or submodule holds no bytes to compare.
            return std::ops::ControlFlow::Continue(());
        }
        let Some(path) = self.accepted(self.inner.path()) else {
            return std::ops::ControlFlow::Continue(());
        };
        let change = RecordedChange {
            respelled: self
                .workspace
                .stored_name(&path, self.inner.path())
                .is_some(),
            path: path.into_owned(),
            old,
            new,
        };
        self.changes.push(change);
        std::ops::ControlFlow::Continue(())
    }
}

/// The comparison's per-change instruction, spelled once.
type ChangeVisitAction = std::ops::ControlFlow<()>;

/// The kind of the object a revision resolved to, for the refusal that
/// names it.
fn object_kind(repository: &gix::Repository, id: gix::ObjectId) -> String {
    repository
        .find_header(id)
        .map_or_else(|_| "unknown".to_owned(), |header| header.kind().to_string())
}

/// The existing canonical root of `repository`'s main worktree, when it is
/// a readable directory.
pub(crate) fn main_worktree_root(repository: &gix::Repository) -> Option<PathBuf> {
    let main = repository.main_repo().ok()?;
    if main.is_bare() || !main.worktree()?.dot_git_exists() {
        return None;
    }
    let root = std::fs::canonicalize(main.workdir()?).ok()?;
    std::fs::read_dir(&root).ok()?;
    root.is_dir().then_some(root)
}

use gix::bstr::ByteSlice as _;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{commit_all, git, init};
    use std::fs;

    fn repository_fixture() -> tempfile::TempDir {
        let directory = tempfile::tempdir().expect("temp dir");
        init(directory.path());
        fs::write(directory.path().join("lib.rs"), "pub fn beacon() {}\n").expect("source");
        commit_all(directory.path(), "introduce beacon");
        directory
    }

    fn add_linked_worktree(repository: &Path, parent: &Path) -> PathBuf {
        let linked = parent.join("linked");
        git(
            repository,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                linked.to_str().expect("temporary path is UTF-8"),
                "HEAD",
            ],
        );
        linked
    }

    fn rows(root: &Path) -> WorkingTreeRows {
        Repository::open(root)
            .expect("open")
            .working_tree_rows()
            .expect("status")
            .expect("few files differ")
    }

    fn matches(root: &Path, rows: &WorkingTreeRows) -> bool {
        Repository::open(root)
            .expect("open")
            .working_tree_matches(rows)
            .expect("status")
    }

    #[test]
    fn an_entry_without_a_usable_path_hides_no_other_submodule() {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()
            .expect("capture records");
        let directory = repository_fixture();
        let entry =
            |name: &str, path: &str| format!("[submodule \"{name}\"]\n\turl = ../x\n{path}");
        let entries = [
            entry("missing", ""),
            entry("first", "\tpath = vendor/first\n"),
            entry("empty", "\tpath =\n"),
            entry("absolute", "\tpath = /old\n"),
            entry("outside", "\tpath = ../old\n"),
            entry("last", "\tpath = vendor/last\n"),
        ];
        fs::write(directory.path().join(".gitmodules"), entries.concat()).expect("entries");
        for name in ["first", "last"] {
            fs::create_dir_all(directory.path().join("vendor").join(name).join(".git"))
                .expect("submodule");
        }
        let repository = Repository::open(directory.path()).expect("open");
        let vendor = repository.worktree_root().join("vendor");
        for _ in 0..2 {
            assert_eq!(
                repository.submodule_paths().expect("submodules"),
                [vendor.join("first"), vendor.join("last")]
            );
        }
        assert_eq!(drain.queued_records().len(), 4);
    }

    #[test]
    fn stored_rows_match_until_a_file_of_the_working_tree_changes() {
        let main = repository_fixture();
        let clean = rows(main.path());
        assert!(matches(main.path(), &clean), "an unchanged tree");
        fs::write(main.path().join("extra.rs"), "pub fn extra() {}\n").expect("source");
        assert!(!matches(main.path(), &clean), "an untracked file");
        let untracked = rows(main.path());
        assert!(untracked["extra.rs"].is_some());
        assert!(matches(main.path(), &untracked), "an unchanged dirty tree");
        git(main.path(), &["config", "status.showUntrackedFiles", "no"]);
        assert!(
            matches(main.path(), &untracked) && !matches(main.path(), &clean),
            "status.showUntrackedFiles does not hide it"
        );
        git(main.path(), &["add", "extra.rs"]);
        assert!(
            matches(main.path(), &untracked),
            "staging a file leaves its content"
        );
        assert!(!matches(main.path(), &clean), "a staged file");
        fs::write(main.path().join("extra.rs"), "pub fn extra() -> u8 { 1 }\n").expect("edit");
        assert!(
            !matches(main.path(), &untracked),
            "an edit of a stored file"
        );
        fs::remove_file(main.path().join("extra.rs")).expect("remove");
        assert!(!matches(main.path(), &untracked), "a removed file");
    }

    #[test]
    fn stored_rows_do_not_match_a_file_reset_to_its_commit() {
        let main = repository_fixture();
        fs::write(main.path().join("lib.rs"), "pub fn edited() -> u8 { 1 }\n").expect("edit");
        let edited = rows(main.path());
        git(main.path(), &["checkout", "-q", "--", "lib.rs"]);
        assert!(!matches(main.path(), &edited), "an edit reset to clean");

        fs::remove_file(main.path().join("lib.rs")).expect("remove");
        let removed = rows(main.path());
        assert_eq!(removed["lib.rs"], None, "a removed file has no stat record");
        assert!(matches(main.path(), &removed));
        git(main.path(), &["checkout", "-q", "--", "lib.rs"]);
        assert!(!matches(main.path(), &removed), "a file restored");
    }

    #[test]
    fn rows_leave_out_the_state_folder_and_stop_at_their_bound() {
        let main = repository_fixture();
        let clean = rows(main.path());
        fs::create_dir(main.path().join(".rift")).expect("state folder");
        fs::write(main.path().join(".rift/index"), "rows").expect("state file");
        assert!(matches(main.path(), &clean), "Rift's own files");
        fs::create_dir(main.path().join("generated")).expect("folder");
        for file in 0..=WORKING_TREE_ROWS_MAX {
            fs::write(main.path().join(format!("generated/{file}.rs")), "").expect("file");
        }
        let repository = Repository::open(main.path()).expect("open");
        assert_eq!(repository.working_tree_rows().expect("status"), None);
    }

    /// The rows of a workspace below the repository root name files from that root.
    #[test]
    fn rows_of_a_nested_workspace_have_the_stat_records_of_its_files() {
        let main = repository_fixture();
        fs::create_dir(main.path().join("nested")).expect("folder");
        fs::write(main.path().join("nested/new.rs"), "pub fn new() {}\n").expect("source");
        let nested = rows(&main.path().join("nested"));
        assert!(nested["nested/new.rs"].is_some());
    }

    #[cfg(unix)]
    #[test]
    fn the_working_tree_rows_run_no_filter_driver() {
        let main = repository_fixture();
        fs::write(main.path().join(".gitattributes"), "*.txt filter=mark\n").expect("attributes");
        fs::write(main.path().join("notes.txt"), "notes\n").expect("notes");
        commit_all(main.path(), "add filtered file");
        let marker = main.path().join("driver-ran");
        let command = format!("touch {}; cat", marker.display());
        git(main.path(), &["config", "filter.mark.clean", &command]);
        git(main.path(), &["config", "filter.mark.smudge", "cat"]);
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(main.path().join("notes.txt"), "notes\n").expect("touch");

        Repository::open(main.path())
            .expect("open")
            .working_tree_rows()
            .expect("status");

        assert!(!marker.exists(), "the filter driver ran");
    }

    #[test]
    fn linked_worktree_classification_preserves_independent_repositories_and_submodules() {
        let main = repository_fixture();
        let linked_parent = tempfile::tempdir().expect("linked parent");
        let linked = add_linked_worktree(main.path(), linked_parent.path());
        assert!(Repository::is_linked_worktree(&linked));
        assert!(!Repository::is_linked_worktree(main.path()));
        let ordinary = tempfile::tempdir().expect("ordinary folder");
        assert!(!Repository::is_linked_worktree(ordinary.path()));
        let independent = repository_fixture();
        git(
            main.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                independent
                    .path()
                    .to_str()
                    .expect("temporary path is UTF-8"),
                "module",
            ],
        );
        assert!(!Repository::is_linked_worktree(&main.path().join("module")));
    }

    #[test]
    fn main_worktree_root_is_same_from_main_and_linked_worktrees() {
        let main = repository_fixture();
        let linked_parent = tempfile::tempdir().expect("linked parent");
        let linked = add_linked_worktree(main.path(), linked_parent.path());
        let canonical_main = fs::canonicalize(main.path()).expect("main root is readable");
        let exclude = canonical_main.join(".git/info/exclude");
        if exclude.is_file() {
            fs::remove_file(&exclude).expect("remove repository exclusion file");
        }

        let main_repository = Repository::open(main.path()).expect("main repository");
        let linked_repository = Repository::open(&linked).expect("linked repository");
        let main_common = fs::canonicalize(main_repository.common_directory())
            .expect("main common directory is readable");
        let linked_common = fs::canonicalize(linked_repository.common_directory())
            .expect("linked common directory is readable");
        assert_eq!(
            main_repository.main_worktree_root(),
            Some(canonical_main.clone())
        );
        assert_eq!(linked_repository.main_worktree_root(), Some(canonical_main));
        assert_eq!(main_common, linked_common);
        assert_eq!(
            main_repository.exclude_path(),
            linked_repository.exclude_path()
        );
        assert_eq!(
            main_repository.exclude_path(),
            main_common.join("info/exclude")
        );
        assert!(!main_repository.exclude_path().exists());
        assert_eq!(main_repository.worktree_root(), main_repository.root());
        assert_eq!(linked_repository.worktree_root(), linked_repository.root());
        for (workspace, repository) in [
            (main.path(), &main_repository),
            (linked.as_path(), &linked_repository),
        ] {
            let nested = workspace.join("src/nested");
            fs::create_dir_all(&nested).expect("nested workspace");
            let nested_repository = Repository::open(&nested).expect("nested repository");
            assert_eq!(
                nested_repository.root(),
                fs::canonicalize(&nested).expect("canonical nested workspace")
            );
            assert_eq!(
                nested_repository.worktree_root(),
                repository.worktree_root()
            );
            assert_eq!(nested_repository.prefix, "src/nested");
            assert_eq!(
                nested_repository.index_lock_path(),
                repository.index_lock_path()
            );
            assert!(!nested_repository.index_lock_path().exists());
        }
        assert_eq!(
            main_repository.index_lock_path(),
            main_repository.common_directory().join("index.lock")
        );
        assert_ne!(
            linked_repository.index_lock_path(),
            main_repository.index_lock_path()
        );
        assert_eq!(
            linked_repository.index_lock_path(),
            fs::canonicalize(linked_repository.inner.git_dir())
                .expect("canonical linked Git directory")
                .join("index.lock")
        );
    }

    #[test]
    fn main_worktree_root_is_none_for_bare_repository() {
        let bare = tempfile::tempdir().expect("bare repository");
        git(bare.path(), &["init", "--bare", "-q"]);
        let repository = gix::discover(bare.path()).expect("bare repository opens");

        assert!(repository.is_bare());
        assert_eq!(main_worktree_root(&repository), None);
    }

    #[test]
    fn main_worktree_root_is_none_after_main_worktree_is_removed() {
        let main = repository_fixture();
        let main_root = main.path().to_path_buf();
        let linked_parent = tempfile::tempdir().expect("linked parent");
        let linked = add_linked_worktree(&main_root, linked_parent.path());
        let repository = Repository::open(&linked).expect("linked repository");

        fs::remove_dir_all(&main_root).expect("remove main worktree");

        assert_eq!(repository.main_worktree_root(), None);
    }

    #[test]
    fn repository_open_refuses_an_ordinary_folder() {
        let directory = tempfile::tempdir().expect("ordinary folder");

        assert!(Repository::open(directory.path()).is_err());
    }

    fn include_all(_: &str) -> bool {
        true
    }

    /// The paths two revisions differ in: the added file, the modified one,
    /// and the removed one, with the untouched file left out.
    #[test]
    fn test_changed_blobs_lists_additions_modifications_and_deletions() {
        let directory = repository_fixture();
        let root = directory.path();
        fs::write(root.join("steady.rs"), "pub fn steady() {}\n").expect("source");
        fs::write(root.join("gone.rs"), "pub fn gone() {}\n").expect("source");
        commit_all(root, "baseline");
        git(root, &["tag", "baseline"]);
        fs::write(root.join("lib.rs"), "pub fn beacon(flag: bool) {}\n").expect("source");
        fs::create_dir_all(root.join("nested")).expect("directory");
        fs::write(root.join("nested/added.rs"), "pub fn added() {}\n").expect("source");
        fs::remove_file(root.join("gone.rs")).expect("removal");
        commit_all(root, "change the tree");

        let repository = Repository::open(root).expect("repository");
        let base = repository.resolve("baseline").expect("base resolves");
        let head = repository.resolve("HEAD").expect("head resolves");
        let changed = repository
            .changed_blobs(Some(&base), &head, &include_all)
            .expect("comparison");

        assert_eq!(
            changed
                .blobs()
                .iter()
                .map(crate::ChangedBlob::path)
                .collect::<Vec<_>>(),
            ["gone.rs", "lib.rs", "nested/added.rs"]
        );
    }

    /// Two revisions holding one tree answer no changed path at all.
    #[test]
    fn test_changed_blobs_lists_nothing_for_two_equal_trees() {
        let directory = repository_fixture();
        let repository = Repository::open(directory.path()).expect("repository");
        let head = repository.resolve("HEAD").expect("head resolves");
        let changed = repository
            .changed_blobs(Some(&head), &head, &include_all)
            .expect("comparison");
        assert!(changed.blobs().is_empty());
    }

    /// Every path that passes `includes` is collected.
    #[test]
    fn test_changed_blobs_collects_every_selected_path() {
        let directory = repository_fixture();
        let root = directory.path();
        git(root, &["tag", "baseline"]);
        for index in 0..4 {
            fs::write(root.join(format!("added{index}.rs")), "pub fn added() {}\n")
                .expect("source");
        }
        commit_all(root, "add four files");

        let repository = Repository::open(root).expect("repository");
        let base = repository.resolve("baseline").expect("base resolves");
        let head = repository.resolve("HEAD").expect("head resolves");
        let changed = repository
            .changed_blobs(Some(&base), &head, &include_all)
            .expect("comparison");

        assert_eq!(changed.blobs().len(), 4);
    }

    /// A comparison differing only in excluded files answers no changed path.
    #[test]
    fn test_changed_blobs_filters_excluded_paths() {
        let directory = repository_fixture();
        let root = directory.path();
        git(root, &["tag", "baseline"]);
        fs::create_dir_all(root.join("vendor")).expect("directory");
        for index in 0..4 {
            fs::write(
                root.join(format!("vendor/dep{index}.rs")),
                "pub fn vendored() {}\n",
            )
            .expect("source");
        }
        commit_all(root, "add vendored files");

        let repository = Repository::open(root).expect("repository");
        let base = repository.resolve("baseline").expect("base resolves");
        let head = repository.resolve("HEAD").expect("head resolves");
        let outside_vendor = |path: &str| !path.starts_with("vendor/");
        let changed = repository
            .changed_blobs(Some(&base), &head, &outside_vendor)
            .expect("comparison");

        assert!(changed.blobs().is_empty());
    }

    /// A workspace below the repository root lists changed paths relative to
    /// itself, and never a changed path outside it.
    #[test]
    fn test_changed_blobs_relativizes_to_the_workspace_below_the_repository_root() {
        let directory = repository_fixture();
        let root = directory.path();
        fs::create_dir_all(root.join("inner")).expect("directory");
        fs::write(root.join("inner/lib.rs"), "pub fn inner() {}\n").expect("source");
        commit_all(root, "baseline");
        git(root, &["tag", "baseline"]);
        fs::write(root.join("inner/lib.rs"), "pub fn inner(flag: bool) {}\n").expect("source");
        fs::write(root.join("lib.rs"), "pub fn beacon(flag: bool) {}\n").expect("source");
        commit_all(root, "change both");

        let repository = Repository::open(&root.join("inner")).expect("repository");
        let base = repository.resolve("baseline").expect("base resolves");
        let head = repository.resolve("HEAD").expect("head resolves");
        let changed = repository
            .changed_blobs(Some(&base), &head, &include_all)
            .expect("comparison");

        assert_eq!(
            changed
                .blobs()
                .iter()
                .map(crate::ChangedBlob::path)
                .collect::<Vec<_>>(),
            ["lib.rs"]
        );
    }

    /// A symbolic link is never a comparison's changed path, the same policy
    /// the tree listing applies.
    #[cfg(unix)]
    #[test]
    fn test_changed_blobs_never_lists_a_symbolic_link() {
        let directory = repository_fixture();
        let root = directory.path();
        git(root, &["tag", "baseline"]);
        std::os::unix::fs::symlink("lib.rs", root.join("link.rs")).expect("symlink");
        commit_all(root, "add a link");

        let repository = Repository::open(root).expect("repository");
        let base = repository.resolve("baseline").expect("base resolves");
        let head = repository.resolve("HEAD").expect("head resolves");
        let changed = repository
            .changed_blobs(Some(&base), &head, &include_all)
            .expect("comparison");

        assert!(changed.blobs().is_empty());
    }

    /// A commit whose tree names a subtree the object store does not hold fails
    /// the comparison rather than answering a partial listing.
    #[test]
    fn test_changed_blobs_refuses_a_tree_the_object_store_cannot_read() {
        let directory = repository_fixture();
        let root = directory.path();
        crate::fixture::commit_missing_subtree(root, "refs/heads/broken");

        let repository = Repository::open(root).expect("repository");
        let base = repository.resolve("main").expect("base resolves");
        let broken = repository.resolve("broken").expect("broken resolves");
        let error = repository
            .changed_blobs(Some(&base), &broken, &include_all)
            .expect_err("an unreadable tree must refuse");

        assert_eq!(error.slug(), errors::history::storage::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "operation" && value == "compare commit trees")
        );
    }

    /// A folder whose repository uses an object format this build does not read counts as
    /// live-only, and the log names it once. A repository Git itself refuses stays an error.
    #[test]
    fn a_repository_in_an_unread_object_format_names_the_format() {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()
            .expect("capture records");
        let directory = tempfile::tempdir().expect("temp dir");
        git(directory.path(), &["init", "-q", "--object-format=sha256"]);
        for _ in 0..2 {
            let error = Repository::open(directory.path()).expect_err("no SHA-256 reads");
            assert_eq!(
                error.slug(),
                errors::history::object_format::SLUG,
                "{error}"
            );
            assert_eq!(
                error.message(),
                "Rift does not read repositories with the SHA-256 object format"
            );
            assert_eq!(error.action(), "omit `revision` to read the live files");
            assert!(crate::is_live_only(&error));
        }
        let records = drain.queued_records();
        assert_eq!(records.len(), 1, "{records:?}");
        assert_eq!(records[0].operation(), OBJECT_FORMAT_OPERATION);
        assert_eq!(records[0].level(), "warn");

        let version = ["config", "core.repositoryFormatVersion", "2"];
        git(directory.path(), &version);
        let error = Repository::open(directory.path()).expect_err("no such repository version");
        assert_eq!(error.slug(), errors::history::storage::SLUG, "{error}");
    }

    #[test]
    fn test_open_refuses_a_workspace_without_version_control() {
        let directory = tempfile::tempdir().expect("temp dir");
        let error = Repository::open(directory.path()).expect_err("no repository");
        assert_eq!(error.slug(), errors::history::unversioned::SLUG);
        let canonical = fs::canonicalize(directory.path()).expect("canonical root");
        assert!(
            error
                .context()
                .any(|(key, value)| key == "workspace" && value == canonical.display().to_string())
        );
        assert!(
            error
                .context()
                .any(|(key, value)| key == "requires" && value.contains("git init"))
        );
    }

    #[test]
    fn test_discover_distinguishes_unversioned_and_unreadable_roots() {
        let directory = tempfile::tempdir().expect("workspace");
        assert!(
            Repository::discover(directory.path())
                .expect("unversioned folder")
                .is_none()
        );
        crate::fixture::init(directory.path());
        assert!(
            Repository::discover(directory.path())
                .expect("repository")
                .is_some()
        );
        std::fs::write(directory.path().join(".git/config"), "[core\n")
            .expect("invalid repository configuration");
        let error = Repository::discover(directory.path()).expect_err("invalid configuration");
        assert_eq!(error.slug(), errors::history::storage::SLUG);
        let missing =
            Repository::discover(&directory.path().join("absent")).expect_err("missing workspace");
        assert_eq!(missing.slug(), errors::history::storage::SLUG);
    }

    #[test]
    fn test_open_refuses_a_missing_root_as_storage() {
        let error =
            Repository::open(Path::new("missing-rift-history-root")).expect_err("missing root");
        assert_eq!(error.slug(), errors::history::storage::SLUG);
    }

    #[test]
    fn test_open_finds_the_repository_that_versions_the_workspace() {
        let directory = repository_fixture();
        let repository = Repository::open(directory.path()).expect("repository");
        assert_eq!(
            repository.root(),
            fs::canonicalize(directory.path()).expect("canonical root")
        );
    }

    #[test]
    fn test_resolve_accepts_branch_tag_and_commit_spellings() {
        let directory = repository_fixture();
        git(directory.path(), &["tag", "v-probe"]);
        let repository = Repository::open(directory.path()).expect("repository");
        let by_branch = repository.resolve("main").expect("branch resolves");
        let by_tag = repository.resolve("v-probe").expect("tag resolves");
        let full = by_branch.commit_id();
        assert_eq!(full.len(), 40, "commit id must be the full hex spelling");
        let by_commit = repository.resolve(&full).expect("commit id resolves");
        let by_short = repository.resolve(&full[..8]).expect("short id resolves");
        for resolved in [&by_tag, &by_commit, &by_short] {
            assert_eq!(resolved.commit_id(), full);
        }
    }

    #[test]
    fn test_resolve_refuses_an_unknown_revision() {
        let directory = repository_fixture();
        let repository = Repository::open(directory.path()).expect("repository");
        let error = repository
            .resolve("feature/absent")
            .expect_err("unknown revision");
        assert_eq!(error.slug(), errors::history::revision_unknown::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "rev" && value == "feature/absent")
        );
        assert!(error.to_string().contains("feature/absent"));
    }

    #[test]
    fn test_resolve_refuses_a_revision_naming_a_non_commit() {
        let directory = repository_fixture();
        let repository = Repository::open(directory.path()).expect("repository");
        let error = repository
            .resolve("main^{tree}")
            .expect_err("a tree is not a commit");
        assert_eq!(error.slug(), errors::history::revision_not_commit::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "resolved_kind" && value == "tree")
        );
    }

    #[test]
    fn test_tree_files_lists_committed_files_sorted_and_filtered() {
        let directory = repository_fixture();
        fs::create_dir_all(directory.path().join("src")).expect("directory");
        fs::write(directory.path().join("src/extra.rs"), "pub fn extra() {}\n").expect("source");
        fs::write(directory.path().join("README.md"), "prose\n").expect("prose");
        commit_all(directory.path(), "add extra");
        let repository = Repository::open(directory.path()).expect("repository");
        let head = repository.resolve("HEAD").expect("head resolves");
        let all: Vec<String> = repository
            .tree_files(&head, &include_all)
            .expect("listing")
            .iter()
            .map(|file| file.path().to_owned())
            .collect();
        assert_eq!(all, ["README.md", "lib.rs", "src/extra.rs"]);
        let rust_only: Vec<String> = repository
            .tree_files(&head, &|path| {
                Path::new(path)
                    .extension()
                    .is_some_and(|extension| extension == "rs")
            })
            .expect("filtered listing")
            .iter()
            .map(|file| file.path().to_owned())
            .collect();
        assert_eq!(rust_only, ["lib.rs", "src/extra.rs"]);
    }

    #[test]
    fn test_tree_files_serves_the_committed_state_not_the_working_tree() {
        let directory = repository_fixture();
        let repository = Repository::open(directory.path()).expect("repository");
        let head = repository.resolve("main").expect("head resolves");
        fs::write(
            directory.path().join("uncommitted.rs"),
            "pub fn later() {}\n",
        )
        .expect("uncommitted source");
        let listed: Vec<String> = repository
            .tree_files(&head, &include_all)
            .expect("listing")
            .iter()
            .map(|file| file.path().to_owned())
            .collect();
        assert_eq!(
            listed,
            ["lib.rs"],
            "an uncommitted file is not in the revision"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_tree_files_skips_symbolic_links() {
        let directory = repository_fixture();
        std::os::unix::fs::symlink("lib.rs", directory.path().join("alias.rs")).expect("symlink");
        commit_all(directory.path(), "add symlink");
        let repository = Repository::open(directory.path()).expect("repository");
        let head = repository.resolve("HEAD").expect("head resolves");
        let listed: Vec<String> = repository
            .tree_files(&head, &include_all)
            .expect("listing")
            .iter()
            .map(|file| file.path().to_owned())
            .collect();
        assert_eq!(listed, ["lib.rs"], "a symbolic link is never listed");
    }

    #[test]
    fn test_workspace_below_the_repository_root_is_re_relativized() {
        let directory = tempfile::tempdir().expect("temp dir");
        init(directory.path());
        let workspace = directory.path().join("packages/app");
        fs::create_dir_all(&workspace).expect("workspace directory");
        fs::write(workspace.join("lib.rs"), "pub fn nested() {}\n").expect("source");
        fs::write(directory.path().join("outside.rs"), "pub fn outside() {}\n").expect("source");
        commit_all(directory.path(), "introduce nested workspace");
        let repository = Repository::open(&workspace).expect("repository");
        let head = repository.resolve("HEAD").expect("head resolves");
        let listed: Vec<String> = repository
            .tree_files(&head, &include_all)
            .expect("listing")
            .iter()
            .map(|file| file.path().to_owned())
            .collect();
        assert_eq!(
            listed,
            ["lib.rs"],
            "only entries below the workspace are listed, workspace-relative"
        );
    }

    #[test]
    fn test_tree_files_collects_every_selected_file() {
        let directory = repository_fixture();
        fs::create_dir_all(directory.path().join("src")).expect("directory");
        fs::write(directory.path().join("src/extra.rs"), "pub fn extra() {}\n").expect("source");
        fs::write(directory.path().join("src/more.rs"), "pub fn more() {}\n").expect("source");
        commit_all(directory.path(), "grow the tree");
        let repository = Repository::open(directory.path()).expect("repository");
        let head = repository.resolve("HEAD").expect("head resolves");
        let exactly_enough = repository
            .tree_files(&head, &include_all)
            .expect("a budget covering every entry lists the tree");
        assert_eq!(exactly_enough.len(), 3, "three files beside one directory");
    }

    #[test]
    fn test_blob_bytes_reads_content_and_refuses_oversized_blobs() {
        let directory = repository_fixture();
        let repository = Repository::open(directory.path()).expect("repository");
        let head = repository.resolve("HEAD").expect("head resolves");
        let files = repository.tree_files(&head, &include_all).expect("listing");
        let bytes = repository
            .blob_bytes(&files[0], 4_096)
            .expect("bytes within bound");
        assert_eq!(bytes, b"pub fn beacon() {}\n");
        let error = repository
            .blob_bytes(&files[0], 4)
            .expect_err("blob over the byte bound");
        assert_eq!(error.slug(), errors::history::blob_too_large::SLUG);
        assert!(
            error
                .context()
                .any(|(key, value)| key == "size" && value == "19")
        );
    }

    #[test]
    fn test_unborn_repository_refuses_head_as_unknown() {
        let directory = tempfile::tempdir().expect("temp dir");
        init(directory.path());
        let repository = Repository::open(directory.path()).expect("repository");
        let error = repository.resolve("HEAD").expect_err("unborn branch");
        assert_eq!(error.slug(), errors::history::revision_unknown::SLUG);
    }

    #[test]
    fn test_every_history_error_renders_its_registered_identity_and_evidence() {
        let cases = [
            (
                errors::history::unversioned()
                    .workspace(Path::new("/workspace"))
                    .requires("run git init")
                    .error(),
                errors::history::unversioned::SLUG,
                "workspace",
            ),
            (
                errors::history::revision_unknown()
                    .rev("feature/absent")
                    .requires("use a known revision")
                    .error(),
                errors::history::revision_unknown::SLUG,
                "rev",
            ),
            (
                errors::history::revision_not_commit()
                    .rev("main^{tree}")
                    .resolved_kind("tree")
                    .requires("use a commit")
                    .error(),
                errors::history::revision_not_commit::SLUG,
                "resolved_kind",
            ),
            (
                errors::history::blob_too_large()
                    .path(Path::new("src/lib.rs"))
                    .bytes_max(4_usize)
                    .size(19_u64)
                    .error(),
                errors::history::blob_too_large::SLUG,
                "bytes_max",
            ),
            (
                errors::history::storage()
                    .operation("read blob")
                    .detail("object store gone")
                    .error(),
                errors::history::storage::SLUG,
                "operation",
            ),
        ];
        for (error, slug, evidence_key) in cases {
            assert_eq!(error.slug(), slug);
            assert!(
                error.context().any(|(key, _)| key == evidence_key),
                "{slug} must carry {evidence_key} evidence: {error}"
            );
        }
    }

    #[test]
    fn test_tree_files_collects_nested_files() {
        let directory = repository_fixture();
        fs::create_dir_all(directory.path().join("src")).expect("directory");
        fs::write(directory.path().join("src/extra.rs"), "pub fn extra() {}\n").expect("source");
        commit_all(directory.path(), "grow below a directory");
        let repository = Repository::open(directory.path()).expect("repository");
        let head = repository.resolve("HEAD").expect("head resolves");
        let files = repository
            .tree_files(&head, &include_all)
            .expect("nested tree");
        assert_eq!(
            files.iter().map(TreeFile::path).collect::<Vec<_>>(),
            ["lib.rs", "src/extra.rs"]
        );
    }

    /// The loose object file holding `commit_id`.
    fn loose_object(root: &Path, commit_id: &str) -> PathBuf {
        root.join(".git/objects")
            .join(&commit_id[..2])
            .join(&commit_id[2..])
    }

    fn assert_missing_object(error: &RiftError, operation: &str, object_id: &str) {
        let detail = format!("An object with id {object_id} could not be found");
        assert_eq!(error.slug().as_str(), "rift.history.storage");
        assert_eq!(
            error
                .context()
                .collect::<std::collections::BTreeMap<_, _>>(),
            std::collections::BTreeMap::from([
                ("operation", operation.to_owned()),
                ("detail", detail.clone()),
            ])
        );
        assert_eq!(error.context().count(), 2);
        assert_eq!(
            error.message(),
            format!("repository storage failed during {operation}: {detail}")
        );
        assert_eq!(error.action(), "check repository storage and retry");
        assert!(std::error::Error::source(error).is_none());
    }

    #[test]
    fn test_missing_commit_refuses_listing_and_comparison() {
        // Issue #535: all commit readers retain the missing object's identity.
        let directory = repository_fixture();
        let root = directory.path();
        let repository = Repository::open(root).expect("repository");
        let head = repository.resolve("HEAD").expect("head");
        let object_id = head.commit_id();
        drop(repository);
        let path = loose_object(root, &object_id);
        let bytes = fs::read(&path).expect("loose commit");
        fs::remove_file(&path).expect("remove commit");
        let repository = Repository::open(root).expect("repository");

        let error = repository
            .tree_files(&head, &include_all)
            .expect_err("missing commit");
        assert_missing_object(&error, "read commit", &object_id);
        let error = repository
            .changed_blobs(Some(&head), &head, &include_all)
            .expect_err("missing commit");
        assert_missing_object(&error, "read commit", &object_id);
        drop(repository);

        fs::write(&path, bytes).expect("restore commit");
        let restored = Repository::open(root).expect("repository");
        assert_eq!(
            restored
                .tree_files(&head, &include_all)
                .expect("files")
                .len(),
            1
        );
        assert!(
            restored
                .changed_blobs(Some(&head), &head, &include_all)
                .expect("comparison")
                .blobs()
                .is_empty()
        );
    }

    #[test]
    fn test_missing_root_tree_refuses_listing_and_comparison() {
        // Issue #535: a readable commit must not hide an absent root tree.
        let directory = repository_fixture();
        let root = directory.path();
        let repository = Repository::open(root).expect("repository");
        let head = repository.resolve("HEAD").expect("head");
        let object_id = repository.commit_tree(&head).expect("tree").id.to_string();
        drop(repository);
        let path = loose_object(root, &object_id);
        let bytes = fs::read(&path).expect("loose tree");
        fs::remove_file(&path).expect("remove tree");
        let repository = Repository::open(root).expect("repository");

        let error = repository
            .tree_files(&head, &include_all)
            .expect_err("missing tree");
        assert_missing_object(&error, "read commit tree", &object_id);
        let error = repository
            .changed_blobs(Some(&head), &head, &include_all)
            .expect_err("missing tree");
        assert_missing_object(&error, "read commit tree", &object_id);
        drop(repository);

        fs::write(&path, bytes).expect("restore tree");
        let restored = Repository::open(root).expect("repository");
        assert_eq!(
            restored
                .tree_files(&head, &include_all)
                .expect("files")
                .len(),
            1
        );
    }

    #[test]
    fn test_missing_blob_refuses_content_and_recovers_after_object_restoration() {
        // Issue #535: the tree can list a file whose content object is absent.
        let directory = repository_fixture();
        let root = directory.path();
        let repository = Repository::open(root).expect("repository");
        let head = repository.resolve("HEAD").expect("head");
        let files = repository.tree_files(&head, &include_all).expect("files");
        let object_id = files[0].blob_id();
        drop(repository);
        let path = loose_object(root, &object_id);
        let bytes = fs::read(&path).expect("loose blob");
        fs::remove_file(&path).expect("remove blob");
        let repository = Repository::open(root).expect("repository");
        assert_eq!(
            repository.tree_files(&head, &include_all).expect("files"),
            files
        );
        let error = repository
            .blob_bytes(&files[0], 1024)
            .expect_err("missing blob");
        assert_missing_object(&error, "read blob header", &object_id);
        drop(repository);

        fs::write(&path, bytes).expect("restore blob");
        let restored = Repository::open(root).expect("repository");
        assert_eq!(
            restored.blob_bytes(&files[0], 1024).expect("content"),
            b"pub fn beacon() {}\n"
        );
    }

    #[test]
    fn test_missing_subtree_refuses_listing() {
        // Issue #535: a missing nested tree refuses traversal.
        let directory = repository_fixture();
        let root = directory.path();
        crate::fixture::commit_missing_subtree(root, "refs/heads/broken");
        let repository = Repository::open(root).expect("repository");
        let broken = repository.resolve("broken").expect("broken branch");
        let object_id = "0123456789abcdef0123456789abcdef01234567";
        let error = repository
            .tree_files(&broken, &include_all)
            .expect_err("missing subtree");
        assert_missing_object(&error, "walk commit tree", object_id);
    }

    /// Names Git stores and no project path can spell.
    const ODD_NAMES: [&[u8]; 5] = [
        b"evil-\xff.rs",
        b"back\\slash.rs",
        b"tab\there.rs",
        b"line\nbreak.rs",
        b"c:notes.rs",
    ];

    /// One name in composed and in decomposed Unicode.
    const COMPOSED: &str = "caf\u{e9}.rs";
    const DECOMPOSED: &str = "cafe\u{301}.rs";

    /// Commits `files` to a new branch and resolves it.
    fn commit_named(root: &Path, branch: &str, files: &[(&str, &str)]) -> ResolvedRevision {
        let files: Vec<_> = files
            .iter()
            .map(|(name, text)| (name.as_bytes(), *text))
            .collect();
        crate::fixture::commit_raw_paths(root, &files, &format!("refs/heads/{branch}"));
        let repository = Repository::open(root).expect("repository");
        repository.resolve(branch).expect("raw branch resolves")
    }

    #[test]
    fn test_a_decomposed_name_in_a_commit_is_served_under_its_composed_path() {
        let directory = repository_fixture();
        let root = directory.path();
        let revision = commit_named(root, "raw", &[(DECOMPOSED, "text"), ("kept.rs", "")]);
        let repository = Repository::open(root).expect("repository");
        let files = repository
            .tree_files(&revision, &include_all)
            .expect("listing");
        let paths: Vec<_> = files.iter().map(TreeFile::path).collect();
        assert_eq!(paths, [COMPOSED, "kept.rs"]);
        assert_eq!(files[0].stored_path(), DECOMPOSED);
        assert_eq!(files[1].stored_path(), "kept.rs");
        let found = repository.tree_file(&revision, COMPOSED).expect("lookup");
        assert_eq!(found.as_ref(), Some(&files[0]));
        let bytes = repository.blob_bytes(&files[0], 64).expect("text");
        assert_eq!(bytes, b"text");
    }

    #[test]
    fn test_the_composed_one_of_two_spellings_is_served_and_the_log_names_the_other_once() {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("warn")
            .install()
            .expect("capture records");
        let directory = repository_fixture();
        let root = directory.path();
        let revision = commit_named(root, "raw", &[(DECOMPOSED, "second"), (COMPOSED, "first")]);
        let repository = Repository::open(root).expect("repository");
        for _ in 0..3 {
            let files = repository
                .tree_files(&revision, &include_all)
                .expect("listing");
            assert_eq!(files.len(), 1, "{files:?}");
            assert_eq!(files[0].stored_path(), COMPOSED);
            let found = repository.tree_file(&revision, COMPOSED).expect("lookup");
            assert_eq!(found.as_ref(), Some(&files[0]));
        }
        let records = drain.queued_records();
        let named = records.iter().filter(|record| {
            record
                .message()
                .starts_with("a second file with the same name in another Unicode form")
        });
        assert_eq!(named.count(), 1, "{records:?}");
    }

    #[test]
    fn test_a_comparison_goes_by_the_files_served_under_two_spellings() {
        let directory = repository_fixture();
        let root = directory.path();
        let edited = commit_named(root, "edited", &[(DECOMPOSED, "2")]);
        let plain = commit_named(root, "plain", &[(DECOMPOSED, "1")]);
        let renamed = commit_named(root, "renamed", &[(COMPOSED, "2")]);
        let both = commit_named(root, "both", &[(DECOMPOSED, "1"), (COMPOSED, "2")]);
        let hidden = commit_named(root, "hidden", &[(DECOMPOSED, "9"), (COMPOSED, "2")]);
        let repository = Repository::open(root).expect("repository");
        let text = |file: Option<&TreeFile>| {
            let bytes = file.map(|file| repository.blob_bytes(file, 64).expect("text"));
            bytes.map(|bytes| String::from_utf8(bytes).expect("UTF-8"))
        };
        let changed = |base: &ResolvedRevision, head: &ResolvedRevision| -> Vec<_> {
            let changed = repository
                .changed_blobs(Some(base), head, &include_all)
                .expect("comparison");
            let blobs = changed.blobs().iter();
            blobs
                .map(|blob| {
                    (
                        blob.path().to_owned(),
                        text(blob.old_blob()),
                        text(blob.new_blob()),
                    )
                })
                .collect()
        };
        let one = |old: Option<&str>, new: Option<&str>| {
            let text = |text: Option<&str>| text.map(str::to_owned);
            vec![(COMPOSED.to_owned(), text(old), text(new))]
        };
        let nothing = Vec::new();
        assert_eq!(changed(&plain, &edited), one(Some("1"), Some("2")));
        assert_eq!(changed(&edited, &renamed), nothing);
        assert_eq!(changed(&both, &plain), one(Some("2"), Some("1")));
        assert_eq!(changed(&plain, &both), one(Some("1"), Some("2")));
        assert_eq!(changed(&both, &hidden), nothing);
    }

    /// Each of these has a composed form that is not the reverse of a decomposed one.
    #[test]
    fn test_a_comparison_knows_every_spelling_of_a_name() {
        let directory = repository_fixture();
        let root = directory.path();
        for (branch, stored, composed) in [
            ("ohm", "\u{2126}.rs", "\u{3a9}.rs"),
            ("ideograph", "\u{fa19}.rs", "\u{795e}.rs"),
            ("marks", "q\u{307}\u{323}.rs", "q\u{323}\u{307}.rs"),
        ] {
            let first = commit_named(root, &format!("{branch}-1"), &[(stored, "1")]);
            let second = commit_named(root, &format!("{branch}-2"), &[(composed, "2")]);
            let repository = Repository::open(root).expect("repository");
            let changed = repository
                .changed_blobs(Some(&first), &second, &include_all)
                .expect("comparison");
            let [blob] = changed.blobs() else {
                panic!("one file changed: {changed:?}");
            };
            assert_eq!(blob.path(), composed);
            assert_eq!(blob.old_blob().map(TreeFile::stored_path), Some(stored));
            assert_eq!(blob.new_blob().map(TreeFile::stored_path), Some(composed));
        }
    }

    /// One read of a folder serves every lookup of a comparison: once the first one is done, the
    /// others need the folder's object no more.
    #[test]
    fn test_the_lookups_of_a_comparison_read_each_folder_once() {
        let directory = repository_fixture();
        let root = directory.path();
        let names: Vec<_> = (0..20)
            .map(|number| format!("e\u{301}{number}.rs"))
            .collect();
        let files: Vec<_> = names.iter().map(|name| (name.as_str(), "")).collect();
        let revision = commit_named(root, "raw", &files);
        let repository = Repository::open(root).expect("repository");
        let tree = repository.commit_tree(&revision).expect("tree");
        let held = FolderNames::default();
        for (number, name) in names.iter().enumerate() {
            let path = format!("\u{e9}{number}.rs");
            let entry = repository
                .stored_entry((&tree, &held), &path)
                .expect("lookup");
            assert_eq!(&entry.expect("the file").path, name);
            if number == 0 {
                let object = crate::fixture::loose_object(root, &tree.id.to_string());
                fs::rename(object, root.join("moved")).expect("move the folder's object");
            }
        }
    }

    #[test]
    fn test_a_project_in_a_folder_with_a_decomposed_name_finds_its_committed_files() {
        // The Kelvin sign has a composed form, the letter K, that no path gives for it.
        for folder in ["cafe\u{301}", "\u{212a}"] {
            let directory = repository_fixture();
            let project = directory.path().join(folder);
            fs::create_dir(&project).expect("project folder");
            fs::write(project.join("inner.rs"), "pub fn inner() {}\n").expect("source");
            commit_all(directory.path(), "add a project");
            let repository = Repository::open(&project).expect("repository");
            let head = repository.resolve("HEAD").expect("commit");
            let files = repository.tree_files(&head, &include_all).expect("listing");
            let paths: Vec<_> = files.iter().map(TreeFile::path).collect();
            assert_eq!(paths, ["inner.rs"], "{folder}");
            let found = repository.tree_file(&head, "inner.rs").expect("lookup");
            assert_eq!(found.as_ref(), Some(&files[0]), "{folder}");
        }
    }

    #[test]
    fn test_listings_leave_out_a_name_no_project_path_spells_and_keep_the_others() {
        let directory = repository_fixture();
        let root = directory.path();
        let raw = |text: &'static str| {
            let odd = ODD_NAMES.map(|name| (name, text));
            [&odd[..], &[(b"kept.rs".as_slice(), text)]].concat()
        };
        crate::fixture::commit_raw_paths(root, &raw("pub fn first() {}\n"), "refs/heads/first");
        crate::fixture::commit_raw_paths(root, &raw("pub fn second() {}\n"), "refs/heads/second");
        let repository = Repository::open(root).expect("repository");
        let resolve = |name| repository.resolve(name).expect("raw branch resolves");
        let (first, second) = (resolve("first"), resolve("second"));
        let listed = repository
            .tree_files(&first, &include_all)
            .expect("the other files are listed");
        let listed: Vec<_> = listed.iter().map(TreeFile::path).collect();
        assert_eq!(listed, ["kept.rs"]);
        let changed = repository
            .changed_blobs(Some(&first), &second, &include_all)
            .expect("the other files are compared");
        let changed: Vec<_> = changed
            .blobs()
            .iter()
            .map(crate::ChangedBlob::path)
            .collect();
        assert_eq!(changed, ["kept.rs"]);
    }

    #[test]
    fn test_the_log_names_a_left_out_file_once_and_no_file_the_caller_excludes() {
        let (_recorder, mut drain) = rift_tracing::ScopedRecorder::builder()
            .capture("info")
            .install()
            .expect("capture records");
        let directory = repository_fixture();
        let root = directory.path();
        crate::fixture::commit_raw_paths(
            root,
            &[(b"named\\once.rs", ""), (b"excluded\\name.rs", "")],
            "refs/heads/raw",
        );
        let repository = Repository::open(root).expect("repository");
        let raw = repository.resolve("raw").expect("raw branch resolves");
        for _ in 0..3 {
            let files = repository.tree_files(&raw, &|path| !path.starts_with("excluded"));
            assert!(files.expect("listing").is_empty());
        }
        let records = drain.queued_records();
        let naming = |name: &str| {
            let named = records
                .iter()
                .filter(|record| record.fields().contains(name));
            named.count()
        };
        assert_eq!(
            (naming("once.rs"), naming("excluded")),
            (1, 0),
            "{records:?}"
        );
    }
}
