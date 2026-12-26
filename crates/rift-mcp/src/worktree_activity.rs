//! Notices new worktrees and moves of a worktree's `HEAD`, and stores the moment as the
//! worktree's latest activity beside the shared index.
//!
//! The watch covers Git's own control files only: the worktree list below the common
//! directory, the references, and the main `HEAD`. Edits inside a worktree are not watched
//! here, so a worktree that is not indexed costs nothing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use rift_error::{RiftError, errors};
use rift_history::Repository;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::checkout_watch::CheckoutWatch;
use crate::index_management::{set_worktree_activity, unix_millis};

/// What one worktree looked like at the last look.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Seen {
    created: Option<u64>,
    head: Option<String>,
    /// The reference `HEAD` names, so a switch to a branch at the same commit counts.
    branch: Option<String>,
}

/// The worktrees seen so far, by Git worktree name (`None` for the main worktree).
#[derive(Debug, Default)]
struct Seeing {
    worktrees: BTreeMap<Option<String>, Seen>,
    seeded: bool,
}

impl Seeing {
    /// Looks at the worktrees of the repository that holds `root` and stores `now` as the
    /// activity of each one that is new or whose `HEAD` commit moved since the last look.
    /// The first look only records what exists. A worktree whose activity cannot be stored
    /// is tried again at the next look. Answers whether any activity was stored.
    fn look(&mut self, root: &Path, now: u64) -> Result<bool, RiftError> {
        let repository = Repository::open(root)?;
        let live = repository.worktrees()?;
        let mut current = BTreeMap::new();
        let mut touched = false;
        for worktree in &live {
            let seen = Seen {
                created: worktree.created().map(unix_millis),
                head: worktree
                    .head()
                    .map(rift_history::ResolvedRevision::commit_id),
                branch: worktree.branch_ref().map(str::to_owned),
            };
            let name = worktree.name().map(str::to_owned);
            let moved = self.worktrees.get(&name) != Some(&seen);
            if moved && self.seeded {
                if let Err(error) = touch(root, name.as_deref(), &seen, now) {
                    warn_failed(worktree.root(), &error);
                    continue;
                }
                touched = true;
            }
            current.insert(name, seen);
        }
        self.worktrees = current;
        self.seeded = true;
        Ok(touched)
    }
}

/// Stores `now` as the activity of the worktree `name`, keeping its state.
fn touch(root: &Path, name: Option<&str>, seen: &Seen, now: u64) -> Result<(), RiftError> {
    set_worktree_activity(root, (name, seen.created), now)
}

/// Starts the watch of the repository at `root`, on the control files [`CheckoutWatch`]
/// watches for this process. The watch ends with `stop`; the returned task is the watch
/// itself. `changed` wakes every waiter after each look that stored new activity.
///
/// # Errors
/// Reports control files that cannot be watched, or worktrees that cannot be listed.
pub(crate) async fn watch_worktree_activity(
    root: PathBuf,
    (stop, changed): (CancellationToken, Arc<Notify>),
) -> Result<tokio::task::JoinHandle<()>, RiftError> {
    let checkouts = CheckoutWatch::of(&root).await;
    // Subscribed before the first look, so a change during it is looked at again.
    let mut control_changes = checkouts.control_changes()?;
    let mut seeing = Seeing::default();
    let (seeing, first) = tokio::task::spawn_blocking({
        let root = root.clone();
        move || {
            let first = seeing.look(&root, 0);
            (seeing, first)
        }
    })
    .await
    .map_err(|error| {
        errors::server::read_unavailable()
            .operation("worktree activity watch")
            .detail(error.to_string())
            .error()
    })?;
    first?;
    Ok(tokio::spawn(async move {
        // The task holds the watch, and the control files are watched while it is held.
        let _checkouts = checkouts;
        let mut seeing = seeing;
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                told = control_changes.changed() => {
                    if told.is_err() {
                        return;
                    }
                }
            }
            let look_root = root.clone();
            let now = unix_millis(SystemTime::now());
            let joined = tokio::task::spawn_blocking(move || {
                let outcome = seeing.look(&look_root, now);
                (seeing, outcome)
            })
            .await;
            match joined {
                Ok((returned, outcome)) => {
                    seeing = returned;
                    match outcome {
                        Ok(true) => changed.notify_waiters(),
                        Ok(false) => {}
                        Err(error) => warn_failed(&root, &error),
                    }
                }
                Err(_) => return,
            }
        }
    }))
}

fn warn_failed(root: &Path, error: &dyn std::fmt::Display) {
    rift_tracing::warn!(
        component = "mcp",
        operation = "worktree.activity",
        root = %root.display(),
        error = %error,
        "worktree activity could not be read or stored"
    );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::index_management::worktree_states;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// When a watch that stores nothing is reported as hung, before the runner ends the test
    /// without its state. No measure of speed.
    const NOTICE_HUNG: Duration = Duration::from_secs(45);

    /// Waits until `ask` answers, asking again after each look that stored new activity.
    ///
    /// The watch stores before it signals, and the wait is enabled before each question, so an
    /// answer that appears after the question is not missed. After [`NOTICE_HUNG`] the error
    /// names the states stored for the worktrees of `root`.
    async fn noticed<T>(
        root: &Path,
        changed: &Notify,
        mut ask: impl FnMut() -> Option<T>,
    ) -> Result<T, Box<dyn std::error::Error>> {
        let answer = async {
            loop {
                // Enabled before the question: a change during it wakes the wait.
                let woken = changed.notified();
                tokio::pin!(woken);
                woken.as_mut().enable();
                if let Some(found) = ask() {
                    return found;
                }
                woken.await;
            }
        };
        match tokio::time::timeout(NOTICE_HUNG, answer).await {
            Ok(found) => Ok(found),
            Err(_) => Err(format!(
                "the worktree activity was not noticed; stored: {:?}",
                worktree_states(root)
            )
            .into()),
        }
    }

    fn activity_of(root: &Path, name: &str) -> Option<u64> {
        worktree_states(root)
            .ok()?
            .into_iter()
            .find(|entry| entry.name.as_deref() == Some(name))
            .map(|entry| entry.activity)
    }

    fn stored_record(common: &Path, name: &str) -> bool {
        common
            .join(rift_core::constants::RIFT_STATE_DIRECTORY)
            .join("worktree-state")
            .join(format!("linked-{name}.json"))
            .is_file()
    }

    /// A new worktree gets a record, and a switch or commit in it moves its activity.
    #[tokio::test]
    async fn a_new_worktree_and_a_head_move_are_noticed() -> TestResult {
        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add library");
        let common = main.join(".git");
        let stop = CancellationToken::new();
        let changed = Arc::new(Notify::new());
        let task =
            watch_worktree_activity(main.clone(), (stop.clone(), Arc::clone(&changed))).await?;

        let parent = tempfile::tempdir()?;
        let agent = parent.path().join("agent-a");
        let agent_path = agent.to_str().ok_or("temporary path is UTF-8")?;
        rift_history::fixture::git(
            &main,
            &["worktree", "add", "-q", "-b", "feat/a", agent_path],
        );
        noticed(&main, &changed, || {
            stored_record(&common, "agent-a").then_some(())
        })
        .await?;
        let created = activity_of(&main, "agent-a").ok_or("activity of the new worktree")?;

        rift_history::fixture::git(&agent, &["switch", "-q", "-c", "feat/b"]);
        let switched = noticed(&main, &changed, || {
            activity_of(&main, "agent-a").filter(|activity| *activity > created)
        })
        .await?;
        std::fs::write(agent.join("extra.rs"), "pub fn extra() {}\n")?;
        rift_history::fixture::commit_all(&agent, "extra");
        let moved = noticed(&main, &changed, || {
            activity_of(&main, "agent-a").filter(|activity| *activity > switched)
        })
        .await?;
        assert!(moved > switched);

        stop.cancel();
        task.await?;
        Ok(())
    }

    /// The last linked worktree goes and its folder with it; a worktree added later and a
    /// commit in it are still noticed.
    #[tokio::test]
    async fn a_worktree_added_after_the_last_one_was_removed_is_noticed() -> TestResult {
        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add library");
        let common = main.join(".git");
        let parent = tempfile::tempdir()?;
        let first = parent.path().join("agent-a");
        let first_path = first.to_str().ok_or("temporary path is UTF-8")?;
        rift_history::fixture::git(
            &main,
            &["worktree", "add", "-q", "-b", "feat/a", first_path],
        );
        let stop = CancellationToken::new();
        let changed = Arc::new(Notify::new());
        let task =
            watch_worktree_activity(main.clone(), (stop.clone(), Arc::clone(&changed))).await?;
        rift_history::fixture::git(&main, &["worktree", "remove", "--force", first_path]);
        assert!(
            !common.join("worktrees").exists(),
            "Git kept the worktree list"
        );
        tokio::time::sleep(Duration::from_millis(300)).await;

        let second = parent.path().join("codex-1");
        let second_path = second.to_str().ok_or("temporary path is UTF-8")?;
        rift_history::fixture::git(
            &main,
            &["worktree", "add", "-q", "-b", "feat/c", second_path],
        );
        noticed(&main, &changed, || {
            stored_record(&common, "codex-1").then_some(())
        })
        .await?;
        let created = activity_of(&main, "codex-1").ok_or("activity of the new worktree")?;
        std::fs::write(second.join("extra.rs"), "pub fn extra() {}\n")?;
        rift_history::fixture::commit_all(&second, "extra");
        noticed(&main, &changed, || {
            activity_of(&main, "codex-1").filter(|activity| *activity > created)
        })
        .await?;

        stop.cancel();
        task.await?;
        Ok(())
    }

    /// A record the disk refuses to read costs its own worktree the activity, no other one.
    #[cfg(unix)]
    #[test]
    fn a_refused_record_leaves_the_activity_of_the_others() -> TestResult {
        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add library");
        let mut seeing = Seeing::default();
        seeing.look(&main, 0)?;
        let parent = tempfile::tempdir()?;
        for name in ["agent-a", "agent-b", "agent-c"] {
            let path = parent.path().join(name);
            let path = path.to_str().ok_or("temporary path is UTF-8")?;
            rift_history::fixture::git(&main, &["worktree", "add", "-q", "-b", name, path]);
        }
        let records = main.join(".git/.rift/worktree-state");
        std::fs::create_dir_all(&records)?;
        let refused = records.join("linked-agent-b.json");
        // A link to itself refuses every open, whoever runs the test.
        std::os::unix::fs::symlink(&refused, &refused)?;

        assert!(seeing.look(&main, 5)?);
        assert_eq!(activity_of(&main, "agent-a"), Some(5));
        assert_eq!(activity_of(&main, "agent-c"), Some(5));

        assert!(!seeing.look(&main, 6)?, "no other worktree moved");
        std::fs::remove_file(&refused)?;
        assert!(seeing.look(&main, 7)?);
        assert_eq!(activity_of(&main, "agent-b"), Some(7));
        assert_eq!(activity_of(&main, "agent-a"), Some(5));
        Ok(())
    }

    /// The first look records what exists and changes nothing.
    #[test]
    fn the_first_look_stores_nothing() -> TestResult {
        let directory = tempfile::tempdir()?;
        let main = directory.path().canonicalize()?;
        rift_history::fixture::init(&main);
        std::fs::write(main.join("lib.rs"), "pub fn amber() {}\n")?;
        rift_history::fixture::commit_all(&main, "add library");
        let mut seeing = Seeing::default();
        seeing.look(&main, 5)?;
        assert!(!main.join(".git/.rift").exists());
        Ok(())
    }
}
