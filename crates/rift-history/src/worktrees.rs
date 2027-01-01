//! The checkouts of one repository, and revisions resolved inside one of them as Git
//! resolves them.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use gix::bstr::ByteSlice as _;
use rift_error::{RiftError, errors};

use crate::repository::{Repository, ResolvedRevision, main_worktree_root};

/// Hex digits of a full SHA-1 commit id.
const FULL_COMMIT_HEX: usize = 40;

/// Registered worktree name and creation time, when Git and the filesystem supply them.
type WorktreeIdentity = (Option<String>, Option<SystemTime>);

/// One checkout of a repository: its main worktree or a linked worktree, as
/// `git worktree list` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitWorktree {
    name: Option<String>,
    root: PathBuf,
    branch: Option<String>,
    head: Option<ResolvedRevision>,
    created: Option<SystemTime>,
    unreadable: Option<String>,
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

    /// The commit `HEAD` names; `None` on an unborn branch, or when `HEAD` cannot be read.
    #[must_use]
    pub const fn head(&self) -> Option<&ResolvedRevision> {
        self.head.as_ref()
    }

    /// Why the checkout's `HEAD`, or the commit it names, cannot be read; `None` when it
    /// can. `git worktree add` writes a `HEAD` that names no commit first.
    #[must_use]
    pub fn unreadable(&self) -> Option<&str> {
        self.unreadable.as_deref()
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

type Names =
    std::collections::BTreeMap<(PathBuf, PathBuf, String), Result<NamedRevision, RiftError>>;

/// The first meaning of each Git name in a project and checkout during one request.
#[derive(Clone, Debug, Default)]
pub struct RevisionNames(std::sync::Arc<std::sync::Mutex<Names>>);

impl RevisionNames {
    /// Resolves a name once, including when several parts of a request run on different workers.
    ///
    /// # Errors
    /// Returns the first refusal of [`Repository::resolve_named`] for this selection.
    pub fn resolve(
        &self,
        project: &Path,
        repository: &Repository,
        name: &str,
    ) -> Result<NamedRevision, RiftError> {
        let key = (
            project.to_owned(),
            repository.worktree_root().to_owned(),
            name.to_owned(),
        );
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(key)
            .or_insert_with(|| repository.resolve_named(name))
            .clone()
    }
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
    /// How many checkouts [`Self::worktrees`] lists for the repository whose
    /// [`Self::common_directory`] is `common_directory`, at least one. Reads Git's list of
    /// worktrees and the folders it names, never a linked worktree's `HEAD`.
    ///
    /// # Errors
    /// Returns a storage refusal when the repository cannot be opened or its worktrees
    /// cannot be listed.
    pub fn checkout_count(common_directory: &Path) -> Result<usize, RiftError> {
        let repository =
            gix::open(common_directory).map_err(|error| storage("open the repository", &error))?;
        let main = main_worktree_root(&repository).is_some();
        let linked = repository
            .worktrees()
            .map_err(|error| storage("list worktrees", &error))?;
        let linked = linked.iter().filter_map(live_root).count();
        Ok((usize::from(main) + linked).max(1))
    }

    /// Lists reachable checkout roots and, separately, registered checkouts whose
    /// settings cannot be read. An unreadable location is identified by its Git directory.
    ///
    /// # Errors
    /// Returns a storage refusal when Git cannot list the registrations.
    pub fn registered_worktree_roots(&self) -> Result<(Vec<PathBuf>, Vec<PathBuf>), RiftError> {
        let mut roots = std::collections::BTreeSet::from([self.worktree_root().to_owned()]);
        let mut offline = Vec::new();
        if let Some(main) = self.main_worktree_root() {
            roots.insert(main);
        } else if let Ok(main) = self.inner.main_repo()
            && let Some(path) = main.workdir()
        {
            offline.push(path.to_owned());
        }
        for proxy in self.linked_worktree_registrations()? {
            if let Some(path) = live_root(&proxy) {
                roots.insert(path);
            } else {
                offline.push(proxy.base().unwrap_or_else(|_| proxy.git_dir().to_owned()));
            }
        }
        Ok((roots.into_iter().collect(), offline))
    }

    fn linked_worktree_registrations(&self) -> Result<Vec<gix::worktree::Proxy<'_>>, RiftError> {
        self.inner
            .worktrees()
            .map_err(|error| storage("list worktrees", &error))
    }

    /// Lists Git's worktree names and creation times, including offline checkouts.
    ///
    /// # Errors
    /// Returns a storage refusal when Git cannot list the registrations.
    pub fn registered_worktree_identities(&self) -> Result<Vec<WorktreeIdentity>, RiftError> {
        let main = self
            .inner
            .main_repo()
            .map_err(|error| storage("open the main repository", &error))?;
        let mut identities = Vec::new();
        if !main.is_bare() {
            identities.push((None, None));
        }
        for proxy in self.linked_worktree_registrations()? {
            let name = linked_worktree_name(&proxy)?;
            identities.push((Some(name), created(proxy.git_dir())));
        }
        Ok(identities)
    }

    /// The live checkouts of this repository: the main worktree first, unless the
    /// repository is bare, then each linked worktree whose folder exists, by name.
    ///
    /// A linked worktree whose folder is gone is the prunable entry of
    /// `git worktree list`, and is left out. A checkout whose `HEAD` cannot be read is
    /// listed with the cause, [`GitWorktree::unreadable`].
    ///
    /// # Errors
    /// Returns a storage refusal when the worktrees cannot be listed.
    pub fn worktrees(&self) -> Result<Vec<GitWorktree>, RiftError> {
        listed_worktrees(&self.inner)
    }

    /// Lists the live checkouts through their shared Git directory, even when the
    /// checkout a connection started in has been removed.
    ///
    /// # Errors
    /// Returns a storage refusal when the repository or its worktrees cannot be read.
    pub fn worktrees_at(common_directory: &Path) -> Result<Vec<GitWorktree>, RiftError> {
        let repository =
            gix::open(common_directory).map_err(|error| storage("open the repository", &error))?;
        listed_worktrees(&repository)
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
        self.require_history()?;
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

/// The live checkouts listed through their shared repository.
fn listed_worktrees(repository: &gix::Repository) -> Result<Vec<GitWorktree>, RiftError> {
    let mut worktrees = Vec::new();
    if let Some(root) = main_worktree_root(repository) {
        worktrees.push(checkout(repository.main_repo(), None, root));
    }
    let linked = repository
        .worktrees()
        .map_err(|error| storage("list worktrees", &error))?;
    let mut named = Vec::new();
    for proxy in linked {
        let name = linked_worktree_name(&proxy)?;
        let created = created(proxy.git_dir());
        let Some(root) = live_root(&proxy) else {
            continue;
        };
        let repository = proxy.into_repo_with_possibly_inaccessible_worktree();
        let mut worktree = checkout(repository, Some(name), root);
        worktree.created = created;
        named.push(worktree);
    }
    named.sort_by(|left, right| left.name.cmp(&right.name));
    worktrees.extend(named);
    Ok(worktrees)
}

fn linked_worktree_name(proxy: &gix::worktree::Proxy<'_>) -> Result<String, RiftError> {
    let name = proxy
        .id()
        .map_err(|error| storage("read a worktree's name", &error))?;
    Ok(name.to_str_lossy().into_owned())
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

/// The canonical folder of a linked worktree; `None` when the folder is gone or belongs to
/// another repository.
fn live_root(proxy: &gix::worktree::Proxy<'_>) -> Option<PathBuf> {
    proxy
        .base()
        .ok()
        .and_then(|base| std::fs::canonicalize(base).ok())
        .filter(|root| root.is_dir())
        .filter(|root| points_back(root, proxy.git_dir()))
}

/// The checkout `repository` opens, at `root`, with the cause when it cannot be read.
fn checkout<Failure: std::fmt::Display>(
    repository: Result<gix::Repository, Failure>,
    name: Option<String>,
    root: PathBuf,
) -> GitWorktree {
    let mut worktree = GitWorktree {
        name,
        root,
        branch: None,
        head: None,
        created: None,
        unreadable: None,
    };
    let repository = match repository {
        Ok(repository) => repository,
        Err(error) => {
            worktree.unreadable = Some(error.to_string());
            return worktree;
        }
    };
    if crate::reference_format::ReferenceFormat::of(&repository)
        .require_history()
        .is_err()
    {
        return worktree;
    }
    let mut head = match repository.head() {
        Ok(head) => head,
        Err(error) => {
            worktree.unreadable = Some(error.to_string());
            return worktree;
        }
    };
    worktree.branch = head
        .referent_name()
        .map(|name| name.as_bstr().to_str_lossy().into_owned());
    if !head.is_unborn() {
        match head.peel_to_commit() {
            Ok(commit) => worktree.head = Some(ResolvedRevision { commit: commit.id }),
            Err(error) => worktree.unreadable = Some(error.to_string()),
        }
    }
    worktree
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
