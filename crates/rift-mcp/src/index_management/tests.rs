use std::collections::HashMap;
use std::fs;
use std::path::Path;

use rift_history::fixture::{commit_all, git, init};
use rift_history_store::{HistoryStore, StoreLocation};

use super::{BuildCheckout, IndexProgress, SyncMode, history, info, prune, state, sync};
use crate::validation::ConfigurationState;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn info_observes_only_the_held_sync_lock_and_never_creates_state() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let state = state::state_directory(root)?;
    let before = info(root)?;
    assert_eq!(before.workspaces.len(), 1);
    assert!(before.workspaces.iter().all(|workspace| !workspace.syncing));
    assert!(!state.exists());
    let lock = state::SyncLock::claim(&state)?;
    assert!(info(root)?.workspaces[0].syncing);
    assert!(state::SyncLock::claim(&state).is_err());
    drop(lock);
    assert!(!info(root)?.workspaces[0].syncing);
    Ok(())
}

#[tokio::test]
async fn sync_builds_counts_and_reuses_or_refreshes_git_revisions() -> TestResult {
    let repository = tempfile::tempdir()?;
    let root = repository.path();
    fixture(root)?;
    let progress = std::sync::Mutex::new(Vec::new());
    let record = |event| progress.lock().expect("progress").push(event);
    let first = sync(
        root,
        BuildCheckout::Unversioned,
        SyncMode::Initial,
        3,
        &record,
    )
    .await?;
    assert_eq!(first.revisions_written, 3);
    assert!(first.counts.symbols >= 2);
    assert!(first.counts.edges >= 1);
    assert_eq!(
        *progress.lock().expect("progress"),
        [
            IndexProgress::SourcePrepared,
            IndexProgress::DocumentationWritten,
            IndexProgress::SourceIndexed,
        ]
    );
    let workspace = info(root)?.workspaces.remove(0);
    assert!(workspace.bytes > 0);
    assert_eq!(workspace.counts, Some(first.counts));
    assert!(!workspace.syncing);
    let reused = sync(
        root,
        BuildCheckout::Unversioned,
        SyncMode::Initial,
        3,
        &|_| {},
    )
    .await?;
    assert_eq!(reused.revisions_written, 0);
    let refreshed = sync(root, BuildCheckout::Unversioned, SyncMode::Full, 2, &|_| {}).await?;
    assert_eq!(refreshed.revisions_written, 2);
    Ok(())
}

#[test]
fn worktree_only_pruning_preserves_shared_history_and_unrelated_files() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("project");
    let worktree = directory.path().join("linked");
    fs::create_dir(&root)?;
    fixture(&root)?;
    git(
        &root,
        &[
            "worktree",
            "add",
            "-b",
            "linked",
            worktree.to_str().expect("fixture path"),
        ],
    );
    let root_config = ConfigurationState::accept(&root);
    let worktree_config = ConfigurationState::accept(&worktree);
    let root_state = state::state_directory(&root)?;
    let worktree_state = state::state_directory(&worktree)?;
    assert_eq!(
        history::sync(
            &root,
            &root_state,
            &root_config,
            SyncMode::Initial,
            3,
            &tokio_util::sync::CancellationToken::new(),
        )?,
        3
    );

    let revision = history::store_revision(&worktree_config);
    let shared = StoreLocation::new(&root.join(".git"), &revision);
    let local = StoreLocation::in_worktree_state(&worktree_state, &revision);
    let main = StoreLocation::in_worktree_state(&root_state, &revision);
    fs::create_dir_all(&worktree_state)?;
    fs::create_dir_all(&root_state)?;
    fs::copy(shared.database(), main.database())?;
    fs::copy(shared.database(), local.database())?;
    fs::write(worktree_state.join("operator-file"), b"keep")?;

    assert_eq!(prune(&root, true, 1)?, 2);
    assert_eq!(held(&local)?.len(), 1);
    assert_eq!(held(&shared)?.len(), 3);
    assert_eq!(held(&main)?.len(), 3);
    assert_eq!(fs::read(worktree_state.join("operator-file"))?, b"keep");
    assert_eq!(info(&root)?.workspaces.len(), 2);
    assert_eq!(prune(&root, false, 1)?, 4);
    assert_eq!(held(&shared)?.len(), 1);
    Ok(())
}

fn held(
    location: &StoreLocation,
) -> Result<HashMap<String, rift_history_store::HeldCommit>, rift_error::RiftError> {
    HistoryStore::open(location)?.reader().connect()?.held()
}

fn fixture(root: &Path) -> TestResult {
    init(root);
    fs::write(root.join(".gitignore"), ".rift/\n")?;
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"example\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )?;
    fs::create_dir(root.join("src"))?;
    fs::write(root.join("README.md"), "# Example\n\nCalls beacon.\n")?;
    for step in 0..4 {
        fs::write(
            root.join("src/lib.rs"),
            format!("pub fn beacon() -> u8 {{ {step} }}\npub fn caller() -> u8 {{ beacon() }}\n"),
        )?;
        commit_all(root, &format!("revision {step}"));
    }
    Ok(())
}
