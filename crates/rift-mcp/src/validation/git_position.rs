//! The files a Git command moved, found by comparing two commits.
//!
//! A Git command writes `index.lock`, `HEAD`, or a branch file, and names no source file.
//! The events of the source files it writes arrive on their own. An event of a Git control
//! file is therefore noted only: it moves no epoch, drops no named path, and stops no
//! capture. The supervisor's next turn reads the commit `HEAD` names. The same commit, as
//! after `git status` or `git add`, ends the turn. Another one names the files whose blob
//! ids differ between the two trees, and each is compared by its stat with what the
//! publication holds, so a commit of files already indexed asks for no rebuild, and a
//! switch between branches asks for one of the files that differ.

use std::collections::BTreeSet;
use std::path::Path;

use rift_core::ProjectPath;
use rift_history::{Repository, ResolvedRevision};
use rift_index::PathChanges;
use rift_server::RiftError;

use super::{
    IndexSupervisorContext, IndexValidation, PublishedWorkspace, captured_build_paths_match,
    observed_records, read_published,
};

/// What the Git control files left to compare, and the commit compared last.
#[derive(Debug, Default)]
pub(super) struct GitPosition {
    /// Set by an event of a Git control file, until the supervisor's next turn takes it.
    owed: bool,
    /// The commit whose files the index holds or its pending work names. Absent before the
    /// preparation, in an unversioned workspace, and on an unborn branch.
    compared: Option<ResolvedRevision>,
    /// Set when `HEAD` moved, until a publication holds the files of the commit it names.
    moved: bool,
}

/// Where the working tree stands against the publication after a Git command.
enum Movement {
    /// `HEAD` names no commit that can be read now: an unborn branch, or a reference Git is
    /// replacing.
    Unborn,
    /// The files the commit moved that the publication does not hold.
    Files(ResolvedRevision, BTreeSet<ProjectPath>),
    /// The commit is known and the files it moved are not, or they decide what the
    /// workspace includes: every visible file is compared by its stat.
    Whole(ResolvedRevision),
}

impl IndexValidation {
    /// Notes one event of a Git control file and wakes the supervisor, which compares the
    /// commits; see [`compare_commits`]. No read waits on it: the epoch stays.
    pub(crate) fn observe_git_control(&self) -> Result<(), RiftError> {
        self.locked_git().owed = true;
        let mut pending = self.locked_pending();
        let signalled = self.signal_locked(&mut pending, super::WATCH_ROUTE_GIT);
        drop(pending);
        signalled
    }

    fn locked_git(&self) -> std::sync::MutexGuard<'_, GitPosition> {
        self.git_position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Records `head` as the commit compared last.
    fn record_compared(&self, head: ResolvedRevision) {
        let mut git = self.locked_git();
        git.moved |= git.compared.as_ref() != Some(&head);
        git.compared = Some(head);
    }

    /// The commit compared last, which `HEAD` named then.
    pub(super) fn compared_commit(&self) -> Option<String> {
        let git = self.locked_git();
        git.compared.as_ref().map(ResolvedRevision::commit_id)
    }

    /// Whether `HEAD` moved since the last call. The caller holds a publication made after
    /// the files the move left to read were observed.
    pub(super) fn take_moved_head(&self) -> bool {
        std::mem::take(&mut self.locked_git().moved)
    }

    /// Records one observation of the files that the move to `commit` left to read.
    fn observe_commit_paths(
        &self,
        paths: BTreeSet<ProjectPath>,
        commit: String,
    ) -> Result<u64, RiftError> {
        let mut pending = self.locked_pending();
        let current = self.current_publication();
        let discovery_required = paths
            .iter()
            .any(|path| Self::path_requires_discovery(current.as_deref(), path));
        drop(current);
        pending.retain(paths, self.paths_max);
        if discovery_required && !pending.covers_whole_workspace() {
            self.invalidate_discovery_locked();
        }
        pending.commit = Some(commit);
        let observed = self.observe_locked(&mut pending, super::WATCH_ROUTE_PATHS);
        drop(pending);
        observed
    }

    /// Whether the publication holds every file of `commit`, whose own files it holds. It
    /// does not while the pending work still names files of a commit before it: that work
    /// then covers `commit` too.
    fn holds_commit(&self, commit: &str) -> bool {
        let mut pending = self.locked_pending();
        if let Some(owed) = pending.commit.as_mut() {
            commit.clone_into(owed);
            return false;
        }
        !pending.covers_whole_workspace()
    }
}

/// Records the commit `HEAD` names as a preparation starts, before it reads a file.
pub(super) async fn record_start(context: &IndexSupervisorContext) -> Result<(), RiftError> {
    let root = context.root.clone();
    let head = context
        .lanes
        .collection
        .run_with_cancellation(
            "Git commit discovery",
            context.validation.cancellation.clone(),
            move |_| Ok(head_commit(&root).map(|(_, head)| head)),
        )
        .await?;
    context.validation.locked_git().compared = head;
    Ok(())
}

/// Observes the files a Git command moved, when an event of a control file was noted since
/// the last call.
///
/// The supervisor calls it between two rebuilds. When the publication already holds every
/// file of the new commit, the linked worktrees are offered it as their base here, and a
/// linked worktree whose own `HEAD` moved is compared with the main checkout's, because no
/// rebuild follows; otherwise the rebuild of the named files does both.
///
/// # Errors
///
/// Returns [`RiftError`] when the pool refuses the comparison, or the observation it makes
/// is refused.
pub(crate) async fn compare_commits(context: &IndexSupervisorContext) -> Result<(), RiftError> {
    let validation = &context.validation;
    let compared = {
        let mut git = validation.locked_git();
        if !std::mem::take(&mut git.owed) {
            return Ok(());
        }
        git.compared.clone()
    };
    let current = read_published(&context.published).await.snapshot().0;
    let root = context.root.clone();
    let movement = context
        .lanes
        .collection
        .run_with_cancellation(
            "Git commit comparison",
            validation.cancellation.clone(),
            move |token| {
                Ok(movement(&root, &current, compared.as_ref(), &|| {
                    token.is_cancelled()
                }))
            },
        )
        .await
        .inspect_err(|_| validation.locked_git().owed = true)?;
    match movement {
        // Stays owed: the next turn reads `HEAD` again, and nothing wakes one for it.
        Movement::Unborn => validation.locked_git().owed = true,
        Movement::Whole(head) => {
            validation.record_compared(head);
            validation.observe_whole_workspace()?;
        }
        Movement::Files(head, paths) => {
            let commit = head.commit_id();
            validation.record_compared(head);
            if !paths.is_empty() {
                validation.observe_commit_paths(paths, commit)?;
            } else if validation.holds_commit(&commit)
                && let Some(peers) = &context.peers
            {
                peers
                    .main_published(&context.root, commit, &context.lanes.gate)
                    .await;
                if validation.take_moved_head() {
                    peers.head_moved(&context.root, &context.lanes.gate);
                }
            }
        }
    }
    Ok(())
}

/// The repository that versions `root` and the commit its `HEAD` names, if any.
fn head_commit(root: &Path) -> Option<(Repository, ResolvedRevision)> {
    let repository = Repository::open(root).ok()?;
    let head = repository.resolve("HEAD").ok()?;
    Some((repository, head))
}

/// Compares the commit `HEAD` names with `compared` by the object ids of their trees, and
/// each file that differs with `current` by its stat.
fn movement(
    root: &Path,
    current: &PublishedWorkspace,
    compared: Option<&ResolvedRevision>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Movement {
    let Some((repository, head)) = head_commit(root) else {
        return Movement::Unborn;
    };
    if compared == Some(&head) {
        return Movement::Files(head, BTreeSet::new());
    }
    let (Some(compared), Some(policy), None) = (
        compared,
        current.source_policy.as_deref(),
        current.preparation.as_ref(),
    ) else {
        return Movement::Whole(head);
    };
    let differing = match repository.changed_blobs(Some(compared), &head, &|_| true) {
        Ok(differing) => differing,
        Err(error) => {
            // The whole workspace is compared instead, and this is the failure's only trace.
            rift_tracing::warn!(
                component = "index",
                operation = "index.git.compare",
                error.slug = error.slug().as_str(),
                error = %error,
                "the commits before and after a Git command could not be compared"
            );
            return Movement::Whole(head);
        }
    };
    // A name that is no project path is one no index holds.
    let named: BTreeSet<ProjectPath> = differing
        .blobs()
        .iter()
        .filter_map(|blob| ProjectPath::new(blob.path().to_owned()).ok())
        .collect();
    let Some(records) = observed_records(root, &current.reads, &named, policy) else {
        return Movement::Files(head, named);
    };
    let changes = PathChanges::resolve(records, |path| current.file_record(path));
    let moved: BTreeSet<ProjectPath> = changes.paths().cloned().collect();
    // An ignore file the index holds no record of cannot be compared alone.
    let rules_moved = named.iter().any(|path| {
        let file = root.join(path.as_str());
        policy.decides_inclusion(&file)
            && !policy.is_workspace_configuration(&file)
            && (moved.contains(path) || current.file_record(path).is_none())
    });
    if rules_moved
        || !matches!(
            captured_build_paths_match(root, &current.reads, cancelled),
            Ok(true)
        )
    {
        return Movement::Whole(head);
    }
    Movement::Files(head, moved)
}

#[cfg(test)]
mod tests;
