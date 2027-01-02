//! The commits a history store fill walks, and what each one records and
//! changed.
//!
//! Every read here is a plain object read: no checkout, no `git` subprocess,
//! no filter driver. The walks follow first parents and stop at a shallow
//! clone's recorded boundary.

use std::path::Path;

use gix::bstr::{BStr, BString, ByteSlice as _, ByteVec as _};
use rift_error::{RiftError, errors};

use crate::repository::{
    ChangedPathRecorder, NamedTree, RecordedChange, Repository, ResolvedRevision, TreeFile,
    commit_author, tree_entries,
};
use crate::spelling::FolderNames;

/// One first-parent commit a window holds, with the parent it is compared
/// with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowCommit {
    revision: ResolvedRevision,
    parent: Option<ResolvedRevision>,
    boundary: bool,
}

impl WindowCommit {
    /// The commit.
    #[must_use]
    pub const fn revision(&self) -> &ResolvedRevision {
        &self.revision
    }

    /// Its first parent; `None` for a root commit and for a commit on a
    /// shallow clone's boundary.
    #[must_use]
    pub const fn parent(&self) -> Option<&ResolvedRevision> {
        self.parent.as_ref()
    }

    /// Whether the commit sits on a shallow clone's boundary: it has parents
    /// the repository does not hold.
    #[must_use]
    pub const fn is_boundary(&self) -> bool {
        self.boundary
    }
}

/// The short name and object ID a tag ref names before peeling.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TagTarget {
    name: String,
    id: gix::ObjectId,
}

type TagReference<'repo> = (TagTarget, gix::Reference<'repo>);

/// One tag and the commit it names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaggedCommit {
    name: String,
    revision: ResolvedRevision,
}

impl TaggedCommit {
    /// The tag's short name, such as `v0.0.45`.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The commit the tag names, peeled through an annotated tag.
    #[must_use]
    pub const fn revision(&self) -> &ResolvedRevision {
        &self.revision
    }
}

/// The facts one commit records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitFacts {
    author_name: String,
    author_email: String,
    committed_at: String,
    committed_seconds: i64,
    message: String,
}

impl CommitFacts {
    /// The author's name, as committed.
    #[must_use]
    pub fn author_name(&self) -> &str {
        &self.author_name
    }

    /// The author's email address, as committed.
    #[must_use]
    pub fn author_email(&self) -> &str {
        &self.author_email
    }

    /// The committer time, an RFC 3339 date-time carrying the recorded offset.
    #[must_use]
    pub fn committed_at(&self) -> &str {
        &self.committed_at
    }

    /// The committer time in seconds since the Unix epoch.
    #[must_use]
    pub const fn committed_seconds(&self) -> i64 {
        self.committed_seconds
    }

    /// The full commit message.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// One path two trees hold differently, with the blob each side holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedBlob {
    path: String,
    old: Option<TreeFile>,
    new: Option<TreeFile>,
}

impl ChangedBlob {
    /// The workspace-relative path, forward-slash separated.
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The blob the compared side holds; `None` for an addition, or where
    /// that side holds a symbolic link or a submodule.
    #[must_use]
    pub const fn old_blob(&self) -> Option<&TreeFile> {
        self.old.as_ref()
    }

    /// The blob the commit holds; `None` for a deletion, including a file the
    /// commit replaced with a symbolic link or a submodule.
    #[must_use]
    pub const fn new_blob(&self) -> Option<&TreeFile> {
        self.new.as_ref()
    }
}

/// Every blob two trees hold differently.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedBlobs {
    blobs: Vec<ChangedBlob>,
}

impl ChangedBlobs {
    /// The changed paths, sorted, each once.
    #[must_use]
    pub fn blobs(&self) -> &[ChangedBlob] {
        &self.blobs
    }
}

impl Repository {
    /// The canonical common git directory every worktree of this repository shares:
    /// `git rev-parse --git-common-dir`.
    #[must_use]
    pub fn common_directory(&self) -> &Path {
        &self.common_directory
    }

    /// The default branch commit used by every worktree of this repository.
    ///
    /// The default fetch remote's locally recorded default branch names the local branch
    /// to read. If the branch exists only on the remote, its remote-tracking ref supplies
    /// the commit. Without either branch, the first existing local branch among
    /// `init.defaultBranch`, `main`, and `master` supplies it. The main worktree's
    /// `HEAD` supplies the last fallback, including a detached commit.
    ///
    /// # Errors
    ///
    /// Returns an error for an unreadable reference or commit. An unborn repository
    /// has no default branch commit and returns `None`.
    pub fn default_branch_head(&self) -> Result<Option<ResolvedRevision>, RiftError> {
        self.require_history()?;
        let result = || -> gix::Result<_> {
            let main = self.inner.main_repo()?;
            if let Some(name) = main.remote_default_name(gix::remote::Direction::Fetch) {
                let remote = main.find_remote(name.as_bstr())?;
                if let Some(branch) = remote.default_branch()? {
                    if let Some(commit) = reference_commit(&main, branch.as_bstr())? {
                        return Ok(Some(commit));
                    }
                    let mut head = BString::from("refs/remotes/");
                    head.push_str(&name);
                    head.push_str("/HEAD");
                    if let Some(reference) = main.try_find_reference(head.as_bstr())?
                        && let Some(target) = reference.target().try_name()
                        && let Some(commit) = reference_commit(&main, target.as_bstr())?
                    {
                        return Ok(Some(commit));
                    }
                }
            }

            let configured = main.config_snapshot().string("init.defaultBranch");
            for branch in [
                configured.as_ref().map(|name| name.as_bstr()),
                Some(b"main".as_bstr()),
                Some(b"master".as_bstr()),
            ]
            .into_iter()
            .flatten()
            {
                let mut name = BString::from("refs/heads/");
                name.push_str(branch);
                if let Some(commit) = reference_commit(&main, name.as_bstr())? {
                    return Ok(Some(commit));
                }
            }
            let mut head = main.head()?;
            if head.is_unborn() {
                Ok(None)
            } else {
                Ok(Some(ResolvedRevision {
                    commit: head.peel_to_commit()?.id,
                }))
            }
        };
        result().map_err(|error| {
            errors::history::storage()
                .operation("resolve repository default branch")
                .detail(&error)
                .error()
        })
    }

    /// The commit every live worktree has checked out, this workspace's own first, each
    /// once: the same worktrees as [`Self::live_heads`], read strictly. A worktree on an
    /// unborn branch has nothing checked out and adds none.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the worktrees cannot be listed, or a live worktree, its
    /// `HEAD`, or the commit `HEAD` names cannot be read.
    pub fn checkouts(&self) -> Result<Vec<ResolvedRevision>, RiftError> {
        self.require_history()?;
        let mut heads: Vec<ResolvedRevision> = Vec::new();
        let mut push = |head: Option<ResolvedRevision>| {
            if let Some(head) = head
                && !heads.contains(&head)
            {
                heads.push(head);
            }
        };
        push(checked_out(&self.inner)?);
        let main = self
            .inner
            .main_repo()
            .map_err(|error| storage("open the main worktree", &error))?;
        if !main.is_bare() {
            push(checked_out(&main)?);
        }
        let linked = self
            .inner
            .worktrees()
            .map_err(|error| storage("list worktrees", &error))?;
        for proxy in linked {
            // Git prunes an unlocked worktree whose folder or folder record is gone.
            let live = proxy.is_locked()
                || (proxy.git_dir().join("gitdir").exists()
                    && proxy
                        .base()
                        .map_err(|error| storage("read a worktree's folder", &error))?
                        .exists());
            if !live {
                continue;
            }
            let repository = proxy
                .into_repo_with_possibly_inaccessible_worktree()
                .map_err(|error| storage("open a linked worktree", &error))?;
            push(checked_out(&repository)?);
        }
        Ok(heads)
    }

    /// The `HEAD` commit of every live worktree, this workspace's own first,
    /// each once: the main worktree, and each linked worktree whose folder
    /// still exists or which is locked - the set `git worktree list` gives
    /// less its prunable entries.
    ///
    /// A worktree whose `HEAD` resolves to no commit - an unborn branch, or a
    /// worktree whose repository cannot be opened - holds no window and is
    /// left out.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the common git directory's worktree
    /// folder cannot be listed.
    pub fn live_heads(&self) -> Result<Vec<ResolvedRevision>, RiftError> {
        self.require_history()?;
        let mut heads: Vec<ResolvedRevision> = Vec::new();
        let mut push = |head: Option<gix::ObjectId>| {
            if let Some(commit) = head
                && heads.iter().all(|held| held.commit != commit)
            {
                heads.push(ResolvedRevision { commit });
            }
        };
        push(head_commit(&self.inner));
        if let Ok(main) = self.inner.main_repo()
            && !main.is_bare()
        {
            push(head_commit(&main));
        }
        let linked = self.inner.worktrees().map_err(|error| {
            errors::history::storage()
                .operation("list worktrees")
                .detail(&error)
                .error()
        })?;
        for proxy in linked {
            let live = proxy.is_locked() || proxy.base().is_ok_and(|base| base.exists());
            if !live {
                continue;
            }
            if let Ok(repository) = proxy.into_repo_with_possibly_inaccessible_worktree() {
                push(head_commit(&repository));
            }
        }
        Ok(heads)
    }

    /// Lists the existing main and linked worktree roots, with each checkout once.
    ///
    /// # Errors
    /// Returns an error when the common Git worktree directory cannot be read.
    pub fn worktree_roots(&self) -> Result<Vec<std::path::PathBuf>, RiftError> {
        let mut roots = std::collections::BTreeSet::from([self.worktree_root().to_path_buf()]);
        roots.extend(self.main_worktree_root());
        let linked = self.inner.worktrees().map_err(|error| {
            errors::history::storage()
                .operation("list worktrees")
                .detail(&error)
                .error()
        })?;
        for worktree in linked {
            if let Ok(path) = worktree.base()
                && let Ok(path) = path.canonicalize()
                && path.is_dir()
            {
                roots.insert(path);
            }
        }
        Ok(roots.into_iter().collect())
    }

    /// Whether `path`, which a request names, may be resolved on disk for the workspace at
    /// `root`, as [`rift_core::may_resolve`] decides beside `root` and, only when that is not
    /// enough, beside every worktree of its repository.
    #[must_use]
    pub fn may_resolve(root: &Path, path: &Path) -> bool {
        rift_core::may_resolve(path, [root])
            || Self::open(root)
                .and_then(|repository| repository.worktree_roots())
                .is_ok_and(|roots| {
                    rift_core::may_resolve(path, roots.iter().map(std::path::PathBuf::as_path))
                })
    }

    /// The newest `commits_max` first-parent commits from `start`, newest
    /// first: one commit read per listed commit. A commit on a shallow clone's
    /// boundary has no parent the walk can follow, so it is the last listed.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the object store or the `shallow` file
    /// cannot be read.
    pub fn first_parent_window(
        &self,
        start: &ResolvedRevision,
        commits_max: usize,
    ) -> Result<Vec<WindowCommit>, RiftError> {
        let shallow = self.inner.shallow_commits().map_err(|error| {
            errors::history::storage()
                .operation("read shallow file")
                .detail(&error)
                .error()
        })?;
        let mut window = Vec::new();
        let mut next = Some(start.commit);
        while let Some(id) = next.filter(|_| window.len() < commits_max) {
            let commit = self.inner.find_commit(id).map_err(|error| {
                errors::history::storage()
                    .operation("read commit")
                    .detail(&error)
                    .error()
            })?;
            let boundary = shallow.as_ref().is_some_and(|set| set.contains(&id));
            let parent = if boundary {
                None
            } else {
                commit.parent_ids().next().map(gix::Id::detach)
            };
            window.push(WindowCommit {
                revision: ResolvedRevision { commit: id },
                parent: parent.map(|commit| ResolvedRevision { commit }),
                boundary,
            });
            next = parent;
        }
        Ok(window)
    }

    /// The newest first-parent commits of a worktree that the default branch cannot reach,
    /// at most `commits_max`. Each commit carries its first parent even when the default
    /// branch holds that parent.
    ///
    /// # Errors
    ///
    /// Returns an error when Git cannot read the commits or the shallow boundary.
    pub fn worktree_changes(
        &self,
        head: &ResolvedRevision,
        default: &ResolvedRevision,
        commits_max: usize,
    ) -> Result<Vec<WindowCommit>, RiftError> {
        if head == default || commits_max == 0 {
            return Ok(Vec::new());
        }
        let mut window = self.first_parent_window(head, commits_max)?;
        if let Some(position) = window
            .iter()
            .position(|commit| commit.parent() == Some(default))
        {
            // A descendant of the default tip cannot already be its ancestor.
            window.truncate(position + 1);
            return Ok(window);
        }
        let error = |error: gix::Error| {
            errors::history::storage()
                .operation("read worktree changes against the default branch")
                .detail(&error)
                .error()
        };
        let shallow = self.inner.shallow_commits().map_err(error)?;
        let positions: std::collections::HashMap<_, _> = window
            .iter()
            .enumerate()
            .map(|(index, commit)| (commit.revision.commit, index))
            .collect();
        let mut keep = window.len();
        let mut visited = std::collections::HashSet::new();
        // Parents of the oldest candidate cannot be in its first-parent window.
        if let Some(parent) = window.last().and_then(WindowCommit::parent) {
            visited.insert(parent.commit);
        }
        let mut pending = vec![default.commit];
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            if let Some(&index) = positions.get(&id) {
                keep = keep.min(index);
                if keep == 0 {
                    break;
                }
                // Every ancestor of this candidate is older than every candidate still kept.
                continue;
            }
            if shallow.as_ref().is_some_and(|roots| roots.contains(&id)) {
                continue;
            }
            // Shallow roots cut only their own incoming edges. A sibling of a shallow
            // root can still reach the same parent. Commit dates do not establish ancestry.
            let commit = self.inner.find_commit(id).map_err(error)?;
            pending.extend(commit.parent_ids().map(gix::Id::detach));
        }
        window.truncate(keep);
        Ok(window)
    }

    /// The object IDs named by the selected tags, sorted by short name.
    ///
    /// # Errors
    ///
    /// Returns an error when the reference store cannot be read.
    pub fn tag_targets(&self, include: impl Fn(&str) -> bool) -> Result<Vec<TagTarget>, RiftError> {
        self.tag_references(include)
            .map(|tags| tags.into_iter().map(|(target, _)| target).collect())
    }

    /// The selected tags and their target IDs before peeling, with the commits they name.
    ///
    /// # Errors
    ///
    /// Returns an error when the reference store cannot be read.
    pub fn tagged_commits_and_targets(
        &self,
        include: impl Fn(&str) -> bool,
    ) -> Result<(Vec<TaggedCommit>, Vec<TagTarget>), RiftError> {
        let tags = self.tag_references(include)?;
        let mut commits = Vec::new();
        let mut targets = Vec::with_capacity(tags.len());
        for (target, mut reference) in tags {
            if let Ok(commit) = reference.peel_to_commit() {
                commits.push(TaggedCommit {
                    name: target.name.clone(),
                    revision: ResolvedRevision { commit: commit.id },
                });
            }
            targets.push(target);
        }
        Ok((commits, targets))
    }

    /// Every tag naming a commit, sorted by short name.
    ///
    /// # Errors
    ///
    /// Returns an error when the reference store cannot be read.
    pub fn tagged_commits(&self) -> Result<Vec<TaggedCommit>, RiftError> {
        self.tagged_commits_and_targets(|_| true)
            .map(|(commits, _)| commits)
    }

    fn tag_references(
        &self,
        include: impl Fn(&str) -> bool,
    ) -> Result<Vec<TagReference<'_>>, RiftError> {
        self.require_history()?;
        let error = |operation, detail: String| {
            errors::history::storage()
                .operation(operation)
                .detail(detail)
                .error()
        };
        let references = self
            .inner
            .references()
            .map_err(|source| error("read references", source.to_string()))?;
        let tags = references
            .tags()
            .map_err(|source| error("read tags", source.to_string()))?;
        let mut selected = Vec::new();
        for reference in tags {
            let mut reference =
                reference.map_err(|source| error("read tag", source.to_string()))?;
            let name = reference.name().shorten().to_str_lossy().into_owned();
            if !include(&name) {
                continue;
            }
            if let Some(id) = reference
                .try_id()
                .or_else(|| reference.follow_to_object().ok())
            {
                selected.push((
                    TagTarget {
                        name,
                        id: id.detach(),
                    },
                    reference,
                ));
            }
        }
        selected.sort_by(|left, right| left.0.name.cmp(&right.0.name));
        Ok(selected)
    }

    /// The facts `revision`'s commit records: its author, committer time, and
    /// full message.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] when the commit cannot be read or decoded.
    pub fn commit_facts(&self, revision: &ResolvedRevision) -> Result<CommitFacts, RiftError> {
        let commit = self.inner.find_commit(revision.commit).map_err(|error| {
            errors::history::storage()
                .operation("read commit")
                .detail(&error)
                .error()
        })?;
        let (author_name, author_email) = commit_author(&commit)?;
        let time = commit.time().map_err(|error| {
            errors::history::storage()
                .operation("read commit time")
                .detail(&error)
                .error()
        })?;
        let committed_at = time
            .format(gix::date::time::format::ISO8601_STRICT)
            .map_err(|error| {
                errors::history::storage()
                    .operation("render commit time")
                    .detail(error)
                    .error()
            })?;
        let message = commit.message_raw().map_err(|error| {
            errors::history::storage()
                .operation("read commit message")
                .detail(error)
                .error()
        })?;
        Ok(CommitFacts {
            author_name,
            author_email,
            committed_at,
            committed_seconds: time.seconds,
            message: message.to_str_lossy().into_owned(),
        })
    }

    /// Lists the committed regular files `base` and `head` serve differently,
    /// workspace-relative, passing `includes`, sorted, with the blob each
    /// side serves. A `base` of `None` compares against the empty tree, so
    /// every file `head` holds is an addition.
    ///
    /// The comparison is by blob object id alone and tracks no rename.
    ///
    /// # Errors
    ///
    /// Returns [`RiftError`] for an unreadable object store or a tree
    /// that cannot be decoded.
    pub fn changed_blobs(
        &self,
        base: Option<&ResolvedRevision>,
        head: &ResolvedRevision,
        includes: &dyn Fn(&str) -> bool,
    ) -> Result<ChangedBlobs, RiftError> {
        self.changed_blobs_until(base, head, includes, &|| false)?
            .ok_or_else(|| {
                errors::history::storage()
                    .operation("compare commit trees")
                    .detail("the tree comparison stopped unexpectedly")
                    .error()
            })
    }

    /// Lists changed files until cancellation, discarding a partial comparison.
    ///
    /// # Errors
    /// Returns a storage error for an unreadable commit or tree.
    pub fn changed_blobs_until(
        &self,
        base: Option<&ResolvedRevision>,
        head: &ResolvedRevision,
        includes: &dyn Fn(&str) -> bool,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Option<ChangedBlobs>, RiftError> {
        if cancelled() {
            return Ok(None);
        }
        let head_tree = self.commit_tree(head)?;
        let base_tree = base.map(|base| self.commit_tree(base)).transpose()?;
        let mut recorder = ChangedPathRecorder::new(self, includes, cancelled);
        let base_entries = match &base_tree {
            Some(tree) => tree_entries(tree),
            None => gix::objs::TreeRefIter::from_bytes(&[], head_tree.id.kind()),
        };
        let outcome = gix::diff::tree(
            base_entries,
            tree_entries(&head_tree),
            &mut gix::diff::tree::State::default(),
            &self.inner,
            &mut recorder,
        );
        match outcome {
            Ok(()) => {}
            Err(gix::diff::tree::Error::Cancelled) => return Ok(None),
            Err(error) => {
                return errors::history::storage()
                    .operation("compare commit trees")
                    .detail(&error)
                    .fail();
            }
        }
        let (base_names, head_names) = (FolderNames::default(), FolderNames::default());
        let base = base_tree.as_ref().map(|tree| (tree, &base_names));
        let mut blobs = Vec::new();
        for change in recorder.into_changes() {
            if cancelled() {
                return Ok(None);
            }
            blobs.extend(self.changed_blob(change, (base, (&head_tree, &head_names)))?);
        }
        Ok(Some(ChangedBlobs { blobs }))
    }

    /// The files `base` and `head` serve at the path of `change`, or `None` when they are the
    /// same file under two spellings.
    fn changed_blob(
        &self,
        change: RecordedChange,
        (base, head): (Option<NamedTree<'_, '_>>, NamedTree<'_, '_>),
    ) -> Result<Option<ChangedBlob>, RiftError> {
        let (old, new) = if self.needs_lookup(&change, base.is_some()) {
            let old = match base {
                Some(base) => self.served_file(base, &change.path)?,
                None => None,
            };
            (old, self.served_file(head, &change.path)?)
        } else {
            let file = |(blob, executable)| TreeFile {
                path: change.path.clone(),
                stored: None,
                blob,
                executable,
            };
            (change.old.map(file), change.new.map(file))
        };
        let state = |file: &TreeFile| (file.blob, file.executable);
        let is_same = old.as_ref().map(state) == new.as_ref().map(state);
        Ok((!is_same).then_some(ChangedBlob {
            path: change.path,
            old,
            new,
        }))
    }

    /// Whether a side can serve another file at the path of `change` than the comparison of
    /// stored names tells: one spelling of a name can come or go while the other stays.
    fn needs_lookup(&self, change: &RecordedChange, has_base: bool) -> bool {
        let is_one_sided = has_base && (change.old.is_none() || change.new.is_none());
        change.respelled || (is_one_sided && self.workspace.can_respell(&change.path))
    }
}

/// Resolves one fully qualified ref. An absent ref allows the next branch to be tried.
fn reference_commit(
    repository: &gix::Repository,
    name: &BStr,
) -> gix::Result<Option<ResolvedRevision>> {
    repository
        .try_find_reference(name)?
        .map(|mut reference| {
            Ok(ResolvedRevision {
                commit: reference.peel_to_commit()?.id,
            })
        })
        .transpose()
}

/// The commit `repository`'s `HEAD` has checked out, or `None` on an unborn branch.
fn checked_out(repository: &gix::Repository) -> Result<Option<ResolvedRevision>, RiftError> {
    let result = || -> gix::Result<_> {
        let mut head = repository.head()?;
        if head.is_unborn() {
            return Ok(None);
        }
        Ok(Some(ResolvedRevision {
            commit: head.peel_to_commit()?.id,
        }))
    };
    result().map_err(|error| storage("resolve the checked-out commit", &error))
}

/// The storage refusal of `operation`, failed for `detail`.
fn storage(operation: &'static str, detail: &dyn std::fmt::Display) -> RiftError {
    errors::history::storage()
        .operation(operation)
        .detail(detail)
        .error()
}

/// The commit `repository`'s `HEAD` names; `None` for an unborn branch or a
/// `HEAD` that resolves to nothing.
fn head_commit(repository: &gix::Repository) -> Option<gix::ObjectId> {
    repository.head_id().ok().map(gix::Id::detach)
}

#[cfg(test)]
mod tests;
