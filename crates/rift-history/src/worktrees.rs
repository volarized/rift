//! The checkouts of one repository, and revisions resolved inside one of them as Git
//! resolves them.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gix::bstr::ByteSlice as _;
use rift_error::{RiftError, errors};

use crate::repository::{Repository, ResolvedRevision};

/// Hex digits of a full SHA-1 commit id.
const FULL_COMMIT_HEX: usize = 40;

/// One checkout of a repository: its main worktree or a linked worktree, as
/// `git worktree list` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktree {
    name: Option<String>,
    root: PathBuf,
    branch: Option<String>,
    head: Option<ResolvedRevision>,
    created: Option<SystemTime>,
}

impl GitWorktree {
    /// The Git worktree name, the folder Git keeps for it under `worktrees/`; `None` for
    /// the main worktree, which Git does not name.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Whether this is the main worktree.
    #[must_use]
    pub const fn is_main(&self) -> bool {
        self.name.is_none()
    }

    /// The canonical root folder of the checkout.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The full name of the branch the checkout has, such as `refs/heads/main`; `None`
    /// when `HEAD` is detached.
    #[must_use]
    pub fn branch_ref(&self) -> Option<&str> {
        self.branch.as_deref()
    }

    /// The branch the checkout has, such as `main`; `None` when `HEAD` is detached.
    #[must_use]
    pub fn branch(&self) -> Option<&str> {
        self.branch
            .as_deref()
            .map(|name| name.strip_prefix("refs/heads/").unwrap_or(name))
    }

    /// The commit `HEAD` names; `None` on an unborn branch.
    #[must_use]
    pub const fn head(&self) -> Option<&ResolvedRevision> {
        self.head.as_ref()
    }

    /// When `git worktree add` made a linked worktree: the time of the folder Git keeps
    /// for it under `worktrees/`; `None` for the main worktree, or when the file system
    /// records no such time.
    #[must_use]
    pub const fn created(&self) -> Option<SystemTime> {
        self.created
    }
}

/// A revision resolved to its commit, with the full name of the reference it names when
/// the whole spelling is one, such as `refs/tags/v1` for `v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedRevision {
    reference: Option<String>,
    revision: ResolvedRevision,
}

impl NamedRevision {
    /// The full reference name, such as `refs/heads/main` or `refs/remotes/origin/main`;
    /// `None` for a commit id or a parent such as `HEAD~1`.
    #[must_use]
    pub fn reference(&self) -> Option<&str> {
        self.reference.as_deref()
    }

    /// The commit the revision names.
    #[must_use]
    pub const fn revision(&self) -> &ResolvedRevision {
        &self.revision
    }
}

impl Repository {
    /// The live checkouts of this repository: the main worktree first, unless the
    /// repository is bare, then each linked worktree whose folder exists, by name.
    ///
    /// A linked worktree whose folder is gone is the prunable entry of
    /// `git worktree list`, and is left out.
    ///
    /// # Errors
    /// Returns a storage refusal when the worktrees cannot be listed, or a checkout's
    /// `HEAD` or the commit it names cannot be read.
    pub fn worktrees(&self) -> Result<Vec<GitWorktree>, RiftError> {
        let mut worktrees = Vec::new();
        if let Some(root) = self.main_worktree_root() {
            let main = self
                .inner
                .main_repo()
                .map_err(|error| storage("open the main worktree", &error))?;
            worktrees.push(checkout(&main, None, root)?);
        }
        let linked = self
            .inner
            .worktrees()
            .map_err(|error| storage("list worktrees", &error))?;
        let mut named = Vec::new();
        for proxy in linked {
            let name = proxy
                .id()
                .map_err(|error| storage("read a worktree's name", &error))?
                .to_str_lossy()
                .into_owned();
            let created = created(proxy.git_dir());
            let Some(root) = proxy
                .base()
                .ok()
                .and_then(|base| std::fs::canonicalize(base).ok())
                .filter(|root| root.is_dir())
                .filter(|root| points_back(root, proxy.git_dir()))
            else {
                continue;
            };
            let repository = proxy
                .into_repo_with_possibly_inaccessible_worktree()
                .map_err(|error| storage("open a linked worktree", &error))?;
            let mut worktree = checkout(&repository, Some(name), root)?;
            worktree.created = created;
            named.push(worktree);
        }
        named.sort_by(|left, right| left.name.cmp(&right.name));
        worktrees.extend(named);
        Ok(worktrees)
    }

    /// The index file of this checkout: what `git add` wrote, the staged files.
    #[must_use]
    pub fn index_path(&self) -> PathBuf {
        self.inner.index_path()
    }

    /// Resolves one revision inside this checkout as Git does, keeping the full name of
    /// the reference it names.
    ///
    /// A spelling that is a reference name is looked up in Git's order: as written, then
    /// below `refs/`, `refs/tags/`, `refs/heads/`, `refs/remotes/`, and as a remote's
    /// `HEAD`, so a tag wins over a branch of the same name. A full commit id is never
    /// taken as a reference name. Any other spelling, such as `HEAD~1` or a short commit
    /// id, resolves as [`Self::resolve`] does, with `HEAD` this checkout's own.
    ///
    /// # Errors
    /// Returns `revision_unknown` when the spelling resolves to nothing, and
    /// `revision_not_commit` when it names an object that is not a commit.
    pub fn resolve_named(&self, rev: &str) -> Result<NamedRevision, RiftError> {
        let full_commit =
            rev.len() == FULL_COMMIT_HEX && rev.bytes().all(|b| b.is_ascii_hexdigit());
        let reference = if full_commit {
            None
        } else {
            self.inner.try_find_reference(rev).ok().flatten()
        };
        let Some(mut reference) = reference else {
            return Ok(NamedRevision {
                reference: None,
                revision: self.resolve(rev)?,
            });
        };
        let name = reference.name().as_bstr().to_str_lossy().into_owned();
        let revision = match reference.peel_to_commit() {
            Ok(commit) => ResolvedRevision { commit: commit.id },
            Err(_) => self.resolve(&name)?,
        };
        Ok(NamedRevision {
            reference: Some(name),
            revision,
        })
    }
}

/// Whether the `.git` file in `root` names `administrative`, the entry this repository keeps
/// for the worktree. A folder that belongs to another repository, or to none, does not.
fn points_back(root: &Path, administrative: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join(".git")) else {
        return false;
    };
    let Some(named) = text.lines().find_map(|line| line.strip_prefix("gitdir:")) else {
        return false;
    };
    let named = Path::new(named.trim());
    let named = if named.is_absolute() {
        named.to_path_buf()
    } else {
        root.join(named)
    };
    match (
        std::fs::canonicalize(named),
        std::fs::canonicalize(administrative),
    ) {
        (Ok(named), Ok(administrative)) => named == administrative,
        _ => false,
    }
}

/// The checkout `repository` opens, at `root`.
fn checkout(
    repository: &gix::Repository,
    name: Option<String>,
    root: PathBuf,
) -> Result<GitWorktree, RiftError> {
    let mut head = repository
        .head()
        .map_err(|error| storage("read a worktree's HEAD", &error))?;
    let branch = head
        .referent_name()
        .map(|name| name.as_bstr().to_str_lossy().into_owned());
    let head = if head.is_unborn() {
        None
    } else {
        let commit = head
            .peel_to_commit()
            .map_err(|error| storage("resolve a worktree's HEAD", &error))?;
        Some(ResolvedRevision { commit: commit.id })
    };
    Ok(GitWorktree {
        name,
        root,
        branch,
        head,
        created: None,
    })
}

/// The time Git made the private folder of a linked worktree: its birth time, or the
/// modification time of its `gitdir` file, which `git worktree add` writes once, where the
/// file system records no birth time.
fn created(git_dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(git_dir)
        .and_then(|metadata| metadata.created())
        .or_else(|_| {
            std::fs::metadata(git_dir.join("gitdir")).and_then(|metadata| metadata.modified())
        })
        .ok()
}

fn storage(operation: &'static str, detail: &dyn std::fmt::Display) -> RiftError {
    errors::history::storage()
        .operation(operation)
        .detail(detail)
        .error()
}

#[cfg(test)]
mod tests;
